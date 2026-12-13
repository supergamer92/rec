//! Audio capture (game = the game's own sound, or WASAPI loopback of the default
//! output; mic = an input device) and a clock-driven feeder that streams it all to ffmpeg.
//!
//! - Every source is resampled to 48 kHz stereo, so devices can change rate freely.
//! - Each source runs on its own thread that reopens the device if it disappears or
//!   (for "default") if Windows switches default device, e.g. plugging in headphones.
//! - WASAPI loopback delivers nothing while no sound plays, so the feeder pads
//!   silence based on the wall clock. That keeps the track continuous and in sync.

use anyhow::{Result, anyhow};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const RATE: u32 = 48_000;
/// How much audio each source buffers before playing (absorbs callback jitter).
const LATENCY_FRAMES: usize = RATE as usize * 80 / 1000;
/// How far ahead of the picture the sound is timestamped going into ffmpeg; the
/// recorder takes it back off just before each chunk is written (`setts`), so
/// clips stay in sync.
///
/// Why: ffmpeg keeps its inputs in step by timestamp. When the sound's timestamps
/// trail the picture's by more than ~0.1 s, it stops reading the screen capture
/// until the sound catches up, and Windows.Graphics.Capture drops what it captured
/// meanwhile: 5-10 distinct frames a second for the rest of the session, while
/// the file still says 60 fps. The first frame's time is only an estimate (off by
/// a few hundred ms at times), so a sound stream lined up "exactly" ended up behind
/// often enough. Ahead instead, the sound is what waits, and it waits harmlessly
/// in the pipe.
pub const LEAD: Duration = Duration::from_millis(500);

#[derive(Clone)]
pub enum Kind {
    /// What you hear: loopback of the default output device.
    Loopback,
    /// Just the game: while a fullscreen game runs, only its process's sound
    /// (Discord, music and notifications stay out); everything otherwise.
    GameOnly,
    /// Microphone: "default" or (part of) a device name.
    Mic(String),
}

pub struct Source {
    label: &'static str,
    /// Interleaved stereo f32 @ RATE.
    queue: Mutex<VecDeque<f32>>,
    last_data_ms: AtomicU64,
    epoch: Instant,
}

impl Source {
    fn push(&self, samples: &[f32]) {
        let mut q = self.queue.lock().unwrap();
        q.extend(samples.iter().copied());
        let cap = RATE as usize * 2; // never hold more than ~1s
        if q.len() > cap {
            let excess = q.len() - cap;
            q.drain(..excess);
        }
        drop(q);
        self.last_data_ms.store(self.epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    /// Live listening (mic monitor): append up to `n` samples to `out`, first
    /// dropping any backlog beyond `max_backlog` so what you hear stays current.
    pub fn take_live(&self, out: &mut Vec<f32>, n: usize, max_backlog: usize) {
        let mut q = self.queue.lock().unwrap();
        if q.len() > max_backlog {
            let excess = (q.len() - max_backlog) & !1; // keep L/R pairs aligned
            q.drain(..excess);
        }
        let k = n.min(q.len()) & !1;
        out.extend(q.drain(..k));
    }

    fn idle_ms(&self) -> u64 {
        (self.epoch.elapsed().as_millis() as u64).saturating_sub(self.last_data_ms.load(Ordering::Relaxed))
    }
}

/// Starts a source on its own thread. It keeps (re)opening its device until `stop`.
pub fn spawn_source(kind: Kind, stop: Arc<AtomicBool>) -> Arc<Source> {
    let label = match kind {
        Kind::Loopback | Kind::GameOnly => "game audio",
        Kind::Mic(_) => "microphone",
    };
    let src = Arc::new(Source {
        label,
        queue: Mutex::new(VecDeque::with_capacity(RATE as usize * 2)),
        last_data_ms: AtomicU64::new(0),
        epoch: Instant::now(),
    });
    let s = src.clone();
    std::thread::Builder::new()
        .name(label.into())
        .spawn(move || match kind {
            Kind::GameOnly => game_loop(s, stop),
            kind => device_loop(kind, s, stop),
        })
        .expect("spawn audio thread");
    src
}

fn sleep_unless(stop: &AtomicBool, d: Duration) {
    let end = Instant::now() + d;
    while Instant::now() < end && !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn default_name(host: &cpal::Host, kind: &Kind) -> Option<String> {
    match kind {
        Kind::Loopback | Kind::GameOnly => host.default_output_device()?.name().ok(),
        Kind::Mic(_) => host.default_input_device()?.name().ok(),
    }
}

fn find_device(host: &cpal::Host, kind: &Kind) -> Option<cpal::Device> {
    match kind {
        Kind::Loopback | Kind::GameOnly => host.default_output_device(),
        Kind::Mic(name) if name.eq_ignore_ascii_case("default") || name.is_empty() => host.default_input_device(),
        Kind::Mic(name) => {
            let want = name.to_lowercase();
            host.input_devices().ok()?.find(|d| d.name().is_ok_and(|n| n.to_lowercase().contains(&want)))
        }
    }
}

fn device_loop(kind: Kind, src: Arc<Source>, stop: Arc<AtomicBool>) {
    let host = cpal::default_host();
    let follows_default = match &kind {
        Kind::Loopback | Kind::GameOnly => true,
        Kind::Mic(n) => n.eq_ignore_ascii_case("default") || n.is_empty(),
    };
    let mut complained = false;
    while !stop.load(Ordering::Relaxed) {
        let Some(device) = find_device(&host, &kind) else {
            if !complained {
                crate::log!("{}: no device found, will keep looking", src.label);
                complained = true;
            }
            sleep_unless(&stop, Duration::from_secs(3));
            continue;
        };
        let name = device.name().unwrap_or_default();
        let broken = Arc::new(AtomicBool::new(false));
        match open_stream(&device, &kind, src.clone(), broken.clone()) {
            Ok(stream) => {
                crate::log!("{}: using '{name}'", src.label);
                complained = false;
                loop {
                    sleep_unless(&stop, Duration::from_secs(2));
                    if stop.load(Ordering::Relaxed) || broken.load(Ordering::Relaxed) {
                        break;
                    }
                    if follows_default && default_name(&host, &kind).is_some_and(|d| d != name) {
                        crate::log!("{}: default device changed, switching", src.label);
                        break;
                    }
                }
                drop(stream);
            }
            Err(e) => {
                if !complained {
                    crate::log!("{}: can't open '{name}': {e:#}", src.label);
                    complained = true;
                }
                sleep_unless(&stop, Duration::from_secs(3));
            }
        }
    }
}

fn open_stream(device: &cpal::Device, kind: &Kind, src: Arc<Source>, broken: Arc<AtomicBool>) -> Result<cpal::Stream> {
    let supported = match kind {
        Kind::Loopback | Kind::GameOnly => device.default_output_config()?,
        Kind::Mic(_) => device.default_input_config()?,
    };
    let channels = supported.channels() as usize;
    let in_rate = supported.sample_rate().0;
    let format = supported.sample_format();
    let config: cpal::StreamConfig = supported.into();

    let err_fn = move |e| {
        crate::log!("audio stream error: {e}");
        broken.store(true, Ordering::Relaxed);
    };

    // Each callback: device format -> stereo f32 -> 48 kHz -> queue. Buffers are
    // reused so the audio thread doesn't allocate in steady state.
    macro_rules! build {
        ($t:ty, $conv:expr) => {{
            let mut rs = Resampler::new(in_rate, RATE);
            let mut stereo: Vec<[f32; 2]> = Vec::new();
            let mut out: Vec<f32> = Vec::new();
            let conv = $conv;
            device.build_input_stream(
                &config,
                move |data: &[$t], _| {
                    stereo.clear();
                    stereo.extend(data.chunks_exact(channels.max(1)).map(|f| {
                        let l = conv(f[0]);
                        [l, if channels > 1 { conv(f[1]) } else { l }]
                    }));
                    out.clear();
                    rs.process(&stereo, &mut out);
                    src.push(&out);
                },
                err_fn,
                None,
            )?
        }};
    }
    let stream = match format {
        cpal::SampleFormat::F32 => build!(f32, |x: f32| x),
        cpal::SampleFormat::I16 => build!(i16, |x: i16| x as f32 / 32768.0),
        cpal::SampleFormat::I32 => build!(i32, |x: i32| x as f32 / 2147483648.0),
        cpal::SampleFormat::U16 => build!(u16, |x: u16| (x as f32 - 32768.0) / 32768.0),
        other => return Err(anyhow!("unsupported sample format {other:?}")),
    };
    stream.play()?;
    Ok(stream)
}

/// Game-only sound. Follows the game: the latest app that went fullscreen, for as
/// long as it runs (alt-tabbing to Discord doesn't change it). With no game, records
/// everything you hear, so desktop clips keep their sound.
fn game_loop(src: Arc<Source>, stop: Arc<AtomicBool>) {
    let host = cpal::default_host();
    let mut target: Option<(u32, String)> = None;
    let mut app: Option<crate::procaudio::Capture> = None;
    let mut system: Option<(cpal::Stream, String, Arc<AtomicBool>)> = None;
    let mut refused: Option<u32> = None; // a pid Windows wouldn't capture: don't retry every second
    while !stop.load(Ordering::Relaxed) {
        if let Some(g) = crate::game::fullscreen_foreground() {
            if target.as_ref().map(|t| t.0) != Some(g.pid) {
                target = Some((g.pid, g.exe));
            }
        }
        if target.as_ref().is_some_and(|t| !crate::game::alive(t.0)) {
            crate::log!("game audio: {} closed, back to everything you hear", target.as_ref().unwrap().1);
            target = None;
            refused = None;
        }
        let want = target.as_ref().filter(|t| refused != Some(t.0));

        if let Some((pid, exe)) = want {
            if app.as_ref().is_none_or(|c| c.pid != *pid || c.broken.load(Ordering::Relaxed)) {
                app = None;
                system = None; // never two producers on one source
                let s = src.clone();
                match crate::procaudio::start(*pid, move |x| s.push(x)) {
                    Ok(c) => {
                        crate::log!("game audio: only {exe}");
                        app = Some(c);
                    }
                    Err(e) => {
                        crate::log!("game audio: can't capture {exe} alone ({e:#}), recording everything");
                        refused = Some(*pid);
                    }
                }
            }
        } else {
            app = None;
        }

        if app.is_none() {
            let stale = system.as_ref().is_some_and(|(_, name, broken)| {
                broken.load(Ordering::Relaxed) || default_name(&host, &Kind::Loopback).is_some_and(|d| d != *name)
            });
            if stale {
                system = None;
            }
            if system.is_none() {
                if let Some(device) = find_device(&host, &Kind::Loopback) {
                    let name = device.name().unwrap_or_default();
                    let broken = Arc::new(AtomicBool::new(false));
                    match open_stream(&device, &Kind::Loopback, src.clone(), broken.clone()) {
                        Ok(s) => {
                            crate::log!("game audio: everything you hear on '{name}'");
                            system = Some((s, name, broken));
                        }
                        Err(e) => crate::log!("game audio: can't open '{name}': {e:#}"),
                    }
                }
            }
        }
        sleep_unless(&stop, Duration::from_secs(1));
    }
}

/// Linear-interpolation resampler. Plenty for game audio and voice, and nearly free.
struct Resampler {
    step: f64,
    t: f64,
    prev: [f32; 2],
}

impl Resampler {
    fn new(in_rate: u32, out_rate: u32) -> Self {
        Self { step: in_rate as f64 / out_rate as f64, t: 0.0, prev: [0.0; 2] }
    }

    fn process(&mut self, input: &[[f32; 2]], out: &mut Vec<f32>) {
        if input.is_empty() {
            return;
        }
        if self.step == 1.0 {
            out.extend(input.iter().flatten());
            return;
        }
        // Positions are measured with `prev` at index 0 and input[i] at index i+1.
        let n = input.len() as f64;
        let mut p = self.t;
        while p < n {
            let i = p as usize;
            let f = (p - i as f64) as f32;
            let a = if i == 0 { self.prev } else { input[i - 1] };
            let b = input[i];
            out.push(a[0] + (b[0] - a[0]) * f);
            out.push(a[1] + (b[1] - a[1]) * f);
            p += self.step;
        }
        self.t = p - n;
        self.prev = input[input.len() - 1];
    }
}

/// What the feeder sends to ffmpeg.
#[derive(Clone)]
pub struct Mix {
    pub game: Option<Arc<Source>>,
    pub mic: Option<Arc<Source>>,
    pub game_volume: f32,
    pub mic_volume: f32,
    /// 6 channels = [mix L/R, game L/R, mic L/R]; ffmpeg splits them into 3 tracks.
    pub separate_tracks: bool,
}

impl Mix {
    pub fn channels(&self) -> u32 {
        if self.separate_tracks && self.game.is_some() && self.mic.is_some() { 6 } else { 2 }
    }
}

#[derive(Default)]
struct PullState {
    primed: bool,
}

/// Takes exactly `n` frames from `src` (padding with silence when it has nothing).
/// Returns how much was queued (frames) when playing: how far behind the device the
/// first frame taken is.
fn pull(src: Option<&Source>, st: &mut PullState, n: usize, out: &mut Vec<[f32; 2]>) -> Option<usize> {
    out.clear();
    let mut depth = None;
    if let Some(src) = src {
        let mut q = src.queue.lock().unwrap();
        let avail = q.len() / 2;
        if !st.primed && avail >= LATENCY_FRAMES {
            st.primed = true;
        }
        if st.primed {
            // Device clock running fast: drop the excess instead of drifting (and
            // letting the sound fall further behind the picture).
            if avail > LATENCY_FRAMES * 2 {
                q.drain(..(avail - LATENCY_FRAMES) * 2);
            }
            depth = Some(q.len() / 2);
            let take = n.min(q.len() / 2);
            let mut it = q.drain(..take * 2);
            while let (Some(l), Some(r)) = (it.next(), it.next()) {
                out.push([l, r]);
            }
            drop(it);
            if take < n {
                st.primed = false; // ran dry (silence or slow device): re-buffer
            }
        } else if src.idle_ms() > 200 {
            q.clear(); // don't let a stale fragment play later
        }
    }
    out.resize(n, [0.0; 2]);
    depth
}

/// Streams audio into `out` (ffmpeg's stdin) until `stop` is set or the pipe breaks.
///
/// Sync: ffmpeg starts each input's timestamps at 0, so sample 0 of this stream
/// lines up with the first captured frame, though the capture only starts ~0.5 s
/// after ffmpeg launches (while sound flows from the start). Left alone, the sound
/// would trail the picture by that, plus our buffering, differently every start.
/// So once the recorder knows when that first frame was captured (`video_start`),
/// the stream is shifted once (dropping or padding a little) so each sample's
/// timestamp is the time it was heard minus that moment, same as the frames.
///
/// ffmpeg reads its stdin in bursts (stalls of 50-450 ms are normal, longer under
/// game load), so the pipe is written from its own thread: this loop keeps time and
/// never waits on ffmpeg. Before, a stalled write made it fall behind, throw away
/// the sound that had piled up meanwhile and pad with silence: choppy audio.
///
/// Sound that doesn't fit while ffmpeg isn't reading (a stall longer than the ~5 s
/// queue, like a slow capture start) goes in as silence once it reads again. It
/// can't be dropped: every later sample would then sit earlier in the stream than
/// it was heard, so the sound would run ahead of the picture, and ffmpeg would hold
/// the picture back waiting for sound to catch up, writing every chunk that much
/// late (seconds missing from the end of clips, kill markers early).
pub fn run_feeder(mix: Mix, out: impl Write + Send + 'static, stop: Arc<AtomicBool>, video_start: Arc<Mutex<Option<Instant>>>) {
    // Up to ~5 s of audio waits for ffmpeg; beyond that ffmpeg is stuck and the
    // recorder's watchdog restarts it.
    feed(mix, out, stop, video_start, 500);
}

/// What the writer thread puts in the pipe: sound, or that many bytes of silence
/// (written in small pieces, so a long stall doesn't cost its length in memory).
enum Piece {
    Sound(Vec<u8>),
    Silence(usize),
}

fn feed(mix: Mix, out: impl Write + Send + 'static, stop: Arc<AtomicBool>, video_start: Arc<Mutex<Option<Instant>>>, chunks: usize) {
    let (tx, rx) = std::sync::mpsc::sync_channel::<Piece>(chunks);
    let broken = Arc::new(AtomicBool::new(false));
    let writer_broken = broken.clone();
    std::thread::spawn(move || {
        let mut out = out;
        let zeros = vec![0u8; 64 * 1024];
        'pieces: for piece in rx {
            match piece {
                Piece::Sound(b) => {
                    if out.write_all(&b).is_err() {
                        break;
                    }
                }
                Piece::Silence(mut n) => {
                    while n > 0 {
                        let k = n.min(zeros.len());
                        if out.write_all(&zeros[..k]).is_err() {
                            break 'pieces;
                        }
                        n -= k;
                    }
                }
            }
        }
        writer_broken.store(true, Ordering::Relaxed); // ffmpeg went away
    });
    // Bytes of sound that didn't fit, owed as silence.
    let owed = std::cell::Cell::new(0usize);
    let send = |bytes: Vec<u8>| {
        use std::sync::mpsc::TrySendError::{Disconnected, Full};
        if owed.get() > 0 {
            match tx.try_send(Piece::Silence(owed.get())) {
                Ok(()) => owed.set(0),
                Err(Full(_)) => {
                    owed.set(owed.get() + bytes.len());
                    return true;
                }
                Err(Disconnected(_)) => return false,
            }
        }
        match tx.try_send(Piece::Sound(bytes)) {
            Ok(()) => true,
            Err(Full(Piece::Sound(b))) => {
                owed.set(owed.get() + b.len());
                true
            }
            Err(Full(_)) => true,
            Err(Disconnected(_)) => false,
        }
    };
    // Lining up drops sound from the start; what's still owed goes first (a long
    // wait for the first frame would otherwise drop that much real sound later).
    let cancel = |want: usize| {
        let c = want.min(owed.get());
        owed.set(owed.get() - c);
        c
    };
    run_clock(mix, &stop, &broken, &video_start, send, cancel);
}

/// Produces the mixed audio in real time, handing each ~10 ms chunk to `send`
/// (false = stop).
/// `cancel(bytes)` takes back up to that much not yet sent, returning how much.
fn run_clock(
    mix: Mix,
    stop: &AtomicBool,
    broken: &AtomicBool,
    video_start: &Mutex<Option<Instant>>,
    mut send: impl FnMut(Vec<u8>) -> bool,
    mut cancel: impl FnMut(usize) -> usize,
) {
    for s in [&mix.game, &mix.mic].into_iter().flatten() {
        s.queue.lock().unwrap().clear();
    }
    let six = mix.channels() == 6;
    let start = Instant::now();
    let mut written: u64 = 0;
    let (mut gs, mut ms) = (PullState::default(), PullState::default());
    let (mut g, mut m) = (Vec::new(), Vec::new());
    let mut bytes: Vec<u8> = Vec::new();
    // The first frame's time the stream is lined up to, once known.
    let mut aligned: Option<Instant> = None;
    // Frames still to drop (sound behind the picture) to bring it into line.
    let mut skip: u64 = 0;

    while !stop.load(Ordering::Relaxed) && !broken.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(10));
        let now = Instant::now();
        let target = (now.duration_since(start).as_secs_f64() * RATE as f64) as u64;
        if target <= written {
            continue;
        }
        let n = (target - written) as usize;
        let gd = pull(mix.game.as_deref(), &mut gs, n, &mut g);
        let md = pull(mix.mic.as_deref(), &mut ms, n, &mut m);

        bytes.clear();
        let mut put = |x: f32| bytes.extend_from_slice(&x.clamp(-1.0, 1.0).to_le_bytes());
        let v0_now = *video_start.lock().unwrap();
        if let (Some(used), Some(v0)) = (aligned, v0_now) {
            // A better estimate came in (the first frame was earlier than thought):
            // the sound is that much short, so pad it.
            if v0 + Duration::from_millis(10) < used {
                let pad = ((used - v0).as_secs_f64() * RATE as f64) as u64;
                let drop = pad.min(skip);
                skip -= drop;
                for _ in 0..(pad - drop) as usize * if six { 6 } else { 2 } {
                    put(0.0);
                }
                aligned = Some(v0);
            }
        }
        if aligned.is_none() {
            if let Some(v0) = v0_now {
                aligned = Some(v0);
                // When the first frame taken now was heard: as far back as was queued
                // (the usual buffering if nothing's playing).
                let depth = gd.or(md).unwrap_or(LATENCY_FRAMES);
                let heard = now.checked_sub(Duration::from_secs_f64(depth as f64 / RATE as f64)).unwrap_or(now);
                // Where it belongs: its time after the first frame.
                let want = if heard >= v0 {
                    (heard - v0).as_secs_f64() * RATE as f64
                } else {
                    -((v0 - heard).as_secs_f64() * RATE as f64)
                } as i64;
                let lead = (LEAD.as_secs_f64() * RATE as f64) as i64;
                let shift = written as i64 - want - lead;
                crate::log!("audio: lined up with the picture ({:+.0} ms)", -(shift + lead) as f64 * 1000.0 / RATE as f64);
                if shift > 0 {
                    let frame_bytes = if six { 24 } else { 8 };
                    let cancelled = cancel(shift as usize * frame_bytes) / frame_bytes;
                    skip = shift as u64 - cancelled as u64;
                } else {
                    for _ in 0..(-shift) as usize * if six { 6 } else { 2 } {
                        put(0.0);
                    }
                }
            }
        }
        for (a, b) in g.iter().zip(&m) {
            if skip > 0 {
                skip -= 1;
                continue;
            }
            let ga = [a[0] * mix.game_volume, a[1] * mix.game_volume];
            let mb = [b[0] * mix.mic_volume, b[1] * mix.mic_volume];
            put(ga[0] + mb[0]);
            put(ga[1] + mb[1]);
            if six {
                put(ga[0]);
                put(ga[1]);
                put(mb[0]);
                put(mb[1]);
            }
        }
        written += n as u64;
        if !send(std::mem::take(&mut bytes)) {
            break;
        }
    }
}

/// How long after it was heard a sample comes out of `run_mixer`: the buffering
/// each source keeps (see `pull`).
pub const HEARD_BEHIND: Duration = Duration::from_millis(LATENCY_FRAMES as u64 * 1000 / RATE as u64);

/// The mixed sound in real time, for the built-in recorder. About every 10 ms
/// `sink` gets the mixer's start time and the new samples, interleaved (2 or 6
/// channels, as `Mix::channels`); false from it stops the mixer. The stream is
/// continuous from the start (silence where nothing plays), paced by the clock:
/// sample `n` was heard `n / RATE` after the start, less `HEARD_BEHIND`.
///
/// No lining up with the picture here, unlike `run_clock`: the recorder stamps
/// frames and samples from the same clock, so there's nothing to estimate.
pub fn run_mixer(mix: Mix, stop: &AtomicBool, mut sink: impl FnMut(Instant, &[f32]) -> bool) {
    for s in [&mix.game, &mix.mic].into_iter().flatten() {
        s.queue.lock().unwrap().clear();
    }
    let six = mix.channels() == 6;
    let start = Instant::now();
    let mut written: u64 = 0;
    let (mut gs, mut ms) = (PullState::default(), PullState::default());
    let (mut g, mut m) = (Vec::new(), Vec::new());
    let mut out: Vec<f32> = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(10));
        let target = (start.elapsed().as_secs_f64() * RATE as f64) as u64;
        if target <= written {
            continue;
        }
        // A gap this long means the PC slept. Give up rather than fill it with
        // silence: the recorder starts over (picture and sound) after one.
        if target - written > RATE as u64 * 5 {
            break;
        }
        let n = (target - written) as usize;
        pull(mix.game.as_deref(), &mut gs, n, &mut g);
        pull(mix.mic.as_deref(), &mut ms, n, &mut m);
        out.clear();
        for (a, b) in g.iter().zip(&m) {
            let ga = [a[0] * mix.game_volume, a[1] * mix.game_volume];
            let mb = [b[0] * mix.mic_volume, b[1] * mix.mic_volume];
            out.extend_from_slice(&[(ga[0] + mb[0]).clamp(-1.0, 1.0), (ga[1] + mb[1]).clamp(-1.0, 1.0)]);
            if six {
                out.extend_from_slice(&[ga[0].clamp(-1.0, 1.0), ga[1].clamp(-1.0, 1.0), mb[0].clamp(-1.0, 1.0), mb[1].clamp(-1.0, 1.0)]);
            }
        }
        written += n as u64;
        if !sink(start, &out) {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pipe that stalls like ffmpeg's stdin does: a quarter second, every ~half
    /// second, then takes everything that piled up.
    struct StallingPipe {
        data: Arc<Mutex<Vec<u8>>>,
        last_stall: Instant,
    }

    impl Write for StallingPipe {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            if self.last_stall.elapsed() > Duration::from_millis(300) {
                std::thread::sleep(Duration::from_millis(250));
                self.last_stall = Instant::now();
            }
            self.data.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A click heard at a known moment must land where a frame captured at that
    /// moment sits: (click - first frame) into the stream, even though the first
    /// frame's time is only known later and sound was flowing before it.
    #[test]
    fn sound_lines_up_with_the_first_frame() {
        let game = Arc::new(Source { label: "test", queue: Mutex::new(VecDeque::new()), last_data_ms: AtomicU64::new(0), epoch: Instant::now() });
        let stop = Arc::new(AtomicBool::new(false));
        let t0 = Instant::now();
        let click_at = t0 + Duration::from_millis(1500);
        let (dev, dev_stop) = (game.clone(), stop.clone());
        let device = std::thread::spawn(move || {
            let mut sent = 0usize;
            while !dev_stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(10));
                let due = (t0.elapsed().as_secs_f64() * RATE as f64) as usize;
                let click = (click_at - t0).as_secs_f64() * RATE as f64;
                let packet: Vec<f32> = (sent..due).flat_map(|i| {
                    let v = if (i as f64 - click).abs() < 0.5 { 0.9 } else { 0.1 };
                    [v, v]
                }).collect();
                dev.push(&packet);
                sent = due;
            }
        });
        let data = Arc::new(Mutex::new(Vec::new()));
        let pipe = StallingPipe { data: data.clone(), last_stall: Instant::now() + Duration::from_secs(60) };
        let mix = Mix { game: Some(game), mic: None, game_volume: 1.0, mic_volume: 1.0, separate_tracks: false };
        let video_start: Arc<Mutex<Option<Instant>>> = Arc::default();
        let (fs, vs) = (stop.clone(), video_start.clone());
        let feeder = std::thread::spawn(move || run_feeder(mix, pipe, fs, vs));
        // The first frame was captured 0.4 s in; the recorder learns that at 0.9 s.
        let first_frame = t0 + Duration::from_millis(400);
        std::thread::sleep(Duration::from_millis(900));
        *video_start.lock().unwrap() = Some(first_frame);
        std::thread::sleep(Duration::from_millis(1600));
        stop.store(true, Ordering::Relaxed);
        feeder.join().unwrap();
        device.join().unwrap();
        std::thread::sleep(Duration::from_millis(200));

        let bytes = data.lock().unwrap();
        let left: Vec<f32> = bytes.chunks_exact(8).map(|f| f32::from_le_bytes(f[..4].try_into().unwrap())).collect();
        let at = left.iter().position(|v| *v > 0.5).expect("click missing") as f64 / RATE as f64;
        // LEAD ahead going in; the recorder's setts takes it off again.
        let want = (click_at - first_frame).as_secs_f64() + LEAD.as_secs_f64();
        assert!((at - want).abs() < 0.02, "click at {at:.3}s in the stream, should be {want:.3}s");
    }

    #[test]
    fn a_stalling_ffmpeg_does_not_chop_the_audio() {
        let game = Arc::new(Source {
            label: "test",
            queue: Mutex::new(VecDeque::new()),
            last_data_ms: AtomicU64::new(0),
            epoch: Instant::now(),
        });
        let stop = Arc::new(AtomicBool::new(false));
        // A device delivering a steady tone in 10 ms packets.
        let (dev, dev_stop) = (game.clone(), stop.clone());
        let device = std::thread::spawn(move || {
            let (start, mut sent) = (Instant::now(), 0usize);
            while !dev_stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(10));
                let due = (start.elapsed().as_secs_f64() * RATE as f64) as usize;
                let packet: Vec<f32> = (sent..due).flat_map(|i| {
                    let v = 0.3 + 0.1 * (i as f32 * 0.05).sin(); // never 0
                    [v, v]
                }).collect();
                dev.push(&packet);
                sent = due;
            }
        });
        let data = Arc::new(Mutex::new(Vec::new()));
        let pipe = StallingPipe { data: data.clone(), last_stall: Instant::now() };
        let mix = Mix { game: Some(game), mic: None, game_volume: 1.0, mic_volume: 1.0, separate_tracks: false };
        let feeder_stop = stop.clone();
        let feeder = std::thread::spawn(move || run_feeder(mix, pipe, feeder_stop, Arc::default()));
        std::thread::sleep(Duration::from_millis(2500));
        stop.store(true, Ordering::Relaxed);
        feeder.join().unwrap();
        device.join().unwrap();
        std::thread::sleep(Duration::from_millis(400)); // let the writer finish

        let bytes = data.lock().unwrap();
        let left: Vec<f32> = bytes.chunks_exact(8).map(|f| f32::from_le_bytes(f[..4].try_into().unwrap())).collect();
        assert!(left.len() > RATE as usize * 3 / 2, "only {} frames arrived", left.len());
        // Skip the start (buffering up to LATENCY_FRAMES is silence by design).
        let body = &left[RATE as usize / 5..];
        let silent = body.iter().filter(|v| **v == 0.0).count();
        assert!(silent < RATE as usize / 100, "{silent} silent frames of {} (chopped)", body.len());
    }

    /// ffmpeg not reading for longer than the queue holds (a slow capture start)
    /// mustn't shorten the stream: the sound it missed comes as silence, so the
    /// stream stays as long as the time that passed.
    #[test]
    fn sound_ffmpeg_missed_still_takes_its_time_in_the_stream() {
        struct LateStart {
            data: Arc<Mutex<Vec<u8>>>,
            started: bool,
        }
        impl Write for LateStart {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                if !self.started {
                    std::thread::sleep(Duration::from_millis(1500));
                    self.started = true;
                }
                self.data.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let stop = Arc::new(AtomicBool::new(false));
        let data = Arc::new(Mutex::new(Vec::new()));
        let pipe = LateStart { data: data.clone(), started: false };
        let mix = Mix { game: None, mic: None, game_volume: 1.0, mic_volume: 1.0, separate_tracks: false };
        let feeder_stop = stop.clone();
        let t0 = Instant::now();
        // A queue of ~0.3 s, so the 1.5 s stall overflows it.
        let feeder = std::thread::spawn(move || feed(mix, pipe, feeder_stop, Arc::default(), 30));
        std::thread::sleep(Duration::from_millis(3000));
        stop.store(true, Ordering::Relaxed);
        feeder.join().unwrap();
        let ran = t0.elapsed().as_secs_f64();
        std::thread::sleep(Duration::from_millis(300)); // let the writer finish
        let got = data.lock().unwrap().len() as f64 / 8.0 / RATE as f64;
        assert!((got - ran).abs() < 0.15, "{got:.2} s of sound for {ran:.2} s");
    }
}
