//! Rec's own recording engine: what ffmpeg was doing, minus ffmpeg.
//!
//! Screen (Windows.Graphics.Capture) -> NVIDIA's encoder -> MPEG-TS chunks, with
//! the sound mixed in, all inside this process. Compared with piping through an
//! ffmpeg child:
//!
//! - Pictures and sound are stamped from one clock (QPC) as they're captured, so
//!   they line up by construction. ffmpeg numbered each input from zero and we had
//!   to estimate when its first frame was; a bad estimate made it hold the capture
//!   back and drop most frames.
//! - Nothing paces the capture but the capture: every frame the screen produces at
//!   the recording rate gets encoded.
//! - A chunk can be ended on demand, so a clip saves at once instead of waiting up
//!   to a chunk's length; and a chunk is always complete, even when recording stops.
//! - The kill detectors get their patches of the screen from the frames already
//!   here (`tap`), instead of each running an ffmpeg with a capture of its own.
//!
//! NVIDIA cards only (H.264). Everything else still records through ffmpeg.

mod aac;
mod capture;
pub mod join;
mod nvenc;
pub mod tap;
mod ts;

use crate::audio::Mix;
use anyhow::{Context, Result, bail};
use std::collections::VecDeque;
use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

pub struct Params {
    /// The monitor to record (HMONITOR).
    pub hmon: isize,
    pub fps: u32,
    pub cursor: bool,
    /// Constant-quality level, as the ffmpeg path's `-cq`.
    pub quality: u32,
    pub segment_seconds: u32,
    /// Positive = sound later.
    pub audio_offset_ms: i64,
}

/// Counters, for the log and the tests.
#[derive(Default)]
pub struct Stats {
    /// Pictures encoded, and how many of those repeated the one before (nothing
    /// new on screen in time).
    pub pictures: AtomicU64,
    pub repeated: AtomicU64,
    /// Frames from the screen that weren't used (it refreshes faster than we record).
    pub unused: AtomicU64,
}

/// How the rest of Rec and a running engine talk to each other.
#[derive(Default)]
pub struct Control {
    /// Raise it to end the chunk being written at the next picture (see
    /// `Buffer::wait_past`). The engine lowers it again.
    pub cut: AtomicBool,
    /// The engine has paused itself: nothing on screen has changed for a while, so
    /// there's nothing to record, and no chunk is open.
    pub idle: AtomicBool,
    /// Don't pause (a recording is running, and has to be continuous).
    pub keep_awake: AtomicBool,
}

/// A running recording. `stop` ends it (the last chunk is finished properly).
pub struct Engine {
    stop: Arc<AtomicBool>,
    control: Arc<Control>,
    done: Arc<Mutex<Option<String>>>,
    pub stats: Arc<Stats>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// Can this PC use the engine at all? (An NVIDIA driver with its encoder library.)
pub fn supported() -> bool {
    nvenc::available()
}

impl Engine {
    /// Starts recording into `dir` as `seg_########.ts`, numbered from `start_index`.
    pub fn start(p: Params, dir: PathBuf, start_index: u64, mix: Option<Mix>) -> Self {
        let (stop, control, done, stats) = (Arc::new(AtomicBool::new(false)), Arc::new(Control::default()), Arc::new(Mutex::new(None)), Arc::new(Stats::default()));
        let (s, c, d, st) = (stop.clone(), control.clone(), done.clone(), stats.clone());
        let thread = std::thread::Builder::new()
            .name("engine".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&p, &dir, start_index, mix, &s, &c, &st)));
                *d.lock().unwrap() = Some(match result {
                    Ok(Ok(())) => "stopped".into(),
                    Ok(Err(e)) => format!("{e:#}"),
                    Err(_) => "the recording engine crashed".into(),
                });
            })
            .ok();
        if thread.is_none() {
            *done.lock().unwrap() = Some("couldn't start the engine thread".into());
        }
        Self { stop, control, done, stats, thread }
    }

    /// Why it ended, once it has ended by itself.
    pub fn finished(&self) -> Option<String> {
        self.done.lock().unwrap().clone()
    }

    pub fn control(&self) -> Arc<Control> {
        self.control.clone()
    }

    /// Paused because the screen is still (so: no new chunks, and that's fine).
    pub fn paused(&self) -> bool {
        self.control.idle.load(Ordering::Relaxed)
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Now, on the clock the capture stamps frames with: QPC, in 100 ns units.
fn qpc() -> i64 {
    use windows_sys::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    let (mut count, mut freq) = (0i64, 0i64);
    unsafe {
        QueryPerformanceCounter(&mut count);
        QueryPerformanceFrequency(&mut freq);
    }
    (count as i128 * 10_000_000 / freq.max(1) as i128) as i64
}

fn init_com() {
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

/// How many frames overdue a slot is before it repeats the last picture.
const LATE: f64 = 3.5;
/// With nothing new on screen for this long, recording pauses until something
/// changes: a PC left alone costs nothing, and its buffer doesn't fill up with a
/// frozen picture. (Windows sends a frame for any change at all, a blinking text
/// cursor included, so this really is a screen nobody is using.)
const STILL: Duration = Duration::from_secs(30);
/// The same, when hardly anything has happened since recording last woke (fewer
/// than `BUSY` frames: the taskbar clock ticking over, not somebody back at the PC).
const STILL_QUIET: Duration = Duration::from_secs(5);
const BUSY: u32 = 30;
/// How often the log gets a line on how recording is going.
const REPORT_EVERY: Duration = Duration::from_secs(600);

/// Which slot a frame from the screen gets, if any. `s`: the slot nearest its
/// time; `last`: the last slot filled (-1 before the first), and whether that was
/// with a copy of the picture before.
fn place(s: i64, last: i64, last_repeated: bool) -> Option<i64> {
    if last >= 0 && s > last + 1 {
        // Nothing came for the slot before its own (a game's frames aren't evenly
        // spaced: three refreshes of a 144 Hz screen can pass without one). It
        // takes that slot, a 60th of a second early, rather than a copy of the old
        // picture going there: measured in Siege, 6 times in 7 another frame is
        // right behind it for its own slot, and would otherwise be thrown away.
        // (It cut copies during play from 150 in 20 s to 5.)
        Some(s - 1)
    } else if s > last {
        Some(s)
    } else if last_repeated {
        // Its slot went to a copy (the frame reached us very late): the next one.
        Some(last + 1)
    } else {
        // The screen refreshes faster than we record; this one isn't needed.
        None
    }
}

/// What the writer thread receives.
enum Msg {
    Video { slot: i64, new_chunk: bool, wall: SystemTime, at: Instant, data: Vec<u8> },
    /// AAC frame number `index` of a track whose first sample was heard at `start` (QPC).
    Audio { track: usize, index: u64, start: i64, data: Vec<u8> },
}

/// The picture side: encodes into slots on a fixed grid, `fps` a second.
struct Video<'a> {
    enc: &'a mut nvenc::Encoder,
    tx: Sender<Msg>,
    stats: &'a Stats,
    cut: &'a AtomicBool,
    /// Buffers the writer is done with, to fill again (a new one per picture cost
    /// a round trip to Windows' memory manager each time).
    spare: Receiver<Vec<u8>>,
    /// The last slot encoded (-1 before the first).
    last: i64,
    /// That one repeated the picture before it.
    last_repeated: bool,
    chunk_start: i64,
    chunk_slots: i64,
    size_hint: usize,
}

impl Video<'_> {
    /// Encodes what's in the encoder's input texture as picture `slot`.
    fn emit(&mut self, slot: i64, repeat: bool) -> Result<()> {
        let cut = self.cut.swap(false, Ordering::Relaxed);
        let new_chunk = self.last < 0 || cut || slot - self.chunk_start >= self.chunk_slots;
        if new_chunk {
            self.chunk_start = slot;
        }
        let mut data = self.spare.try_recv().unwrap_or_default();
        data.clear();
        data.reserve(self.size_hint);
        self.enc.encode(new_chunk, &mut data)?;
        self.size_hint = (data.len() * 3 / 2).clamp(4096, 4 << 20);
        self.last = slot;
        self.last_repeated = repeat;
        self.stats.pictures.fetch_add(1, Ordering::Relaxed);
        if repeat {
            self.stats.repeated.fetch_add(1, Ordering::Relaxed);
        }
        if self.tx.send(Msg::Video { slot, new_chunk, wall: SystemTime::now(), at: Instant::now(), data }).is_err() {
            bail!("the chunk writer stopped");
        }
        Ok(())
    }
}

/// How a stretch of recording ended.
enum End {
    Stopped,
    /// The screen stopped changing.
    Still,
}

fn run(p: &Params, dir: &Path, start_index: u64, mix: Option<Mix>, stop: &AtomicBool, control: &Control, stats: &Stats) -> Result<()> {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL};
    init_com();
    unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }
    let fps = p.fps.clamp(1, 240);
    if mix.is_some() {
        // No AAC encoder on this Windows: fail now, so the recorder falls back.
        aac::Aac::new()?;
    }
    let capture = capture::Capture::new(p.hmon, p.cursor, fps)?;
    let mut taps = tap::Taps::new(p.hmon);
    // Made for the first frame's size, and kept through pauses.
    let mut enc: Option<nvenc::Encoder> = None;
    let mut trust_stamps = true;
    let mut index = start_index;
    let begun = Instant::now();
    loop {
        // Something to record: a new frame from the screen or, once there has been
        // one, being told to carry on regardless (a recording began while paused;
        // the encoder still holds the last picture).
        let first = loop {
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            if capture.closed() {
                bail!("capture item closed");
            }
            taps.service(&capture, None);
            if let Some(f) = capture.next() {
                break Some(f);
            }
            if enc.is_some() && control.keep_awake.load(Ordering::Relaxed) {
                break None;
            }
            if enc.is_none() && begun.elapsed() > Duration::from_secs(5) {
                bail!("no picture from the screen");
            }
            capture.wait(Duration::from_millis(100));
        };
        if enc.is_none() {
            let Some(f) = &first else { continue };
            // H.264 wants even sizes.
            let (w, h) = (f.width & !1, f.height & !1);
            if w < 16 || h < 16 {
                bail!("screen too small to record ({w}x{h})");
            }
            enc = Some(nvenc::Encoder::new(&capture.device, w, h, fps, p.quality)?);
            // Frame times are on the QPC clock: when the frame is shown, which is
            // some ms after it reaches us (the first one, tens of ms before). If
            // this Windows stamps them some other way, they're stamped on arrival.
            let skew = qpc() - f.time;
            trust_stamps = (-10_000_000..10_000_000).contains(&skew);
            crate::log!("engine: recording {w}x{h} at {fps} fps{}", if trust_stamps { "" } else { " (timing frames on arrival)" });
        }
        let Some(encoder) = enc.as_mut() else { continue };
        if control.idle.swap(false, Ordering::Relaxed) {
            crate::log!("engine: the screen changed; recording again");
        }
        let end = stretch(p, fps, &capture, encoder, &mut taps, first, trust_stamps, dir, &mut index, mix.clone(), stop, control, stats)?;
        match end {
            End::Stopped => return Ok(()),
            End::Still => {
                control.idle.store(true, Ordering::Relaxed);
                crate::log!("engine: nothing new on screen; paused until there is");
            }
        }
    }
}

/// One unbroken run of recording: from a first picture until told to stop, or until
/// the screen has been still long enough to pause. Its chunks are numbered from
/// `*index`, which is left at the next free number. Every stretch has its own
/// timeline (timestamps start over), like a restart of the recorder.
#[allow(clippy::too_many_arguments)]
fn stretch(
    p: &Params,
    fps: u32,
    capture: &capture::Capture,
    enc: &mut nvenc::Encoder,
    taps: &mut tap::Taps,
    first: Option<capture::Frame>,
    trust_stamps: bool,
    dir: &Path,
    index: &mut u64,
    mix: Option<Mix>,
    stop: &AtomicBool,
    control: &Control,
    stats: &Stats,
) -> Result<End> {
    let (w, h) = (enc.width, enc.height);
    let stamp = |f: &capture::Frame| if trust_stamps { f.time } else { qpc() };
    let origin = first.as_ref().map_or_else(qpc, |f| stamp(f));

    let (tx, rx) = channel::<Msg>();
    let (spare_tx, spare) = channel::<Vec<u8>>();
    let tracks = mix.as_ref().map_or(0, |m| if m.channels() == 6 { 3 } else { 1 });
    let writer = {
        let (dir, from) = (dir.to_path_buf(), *index);
        std::thread::Builder::new().name("engine-writer".into()).spawn(move || write_chunks(rx, &dir, from, tracks, fps, origin, spare_tx))?
    };
    let audio_stop = Arc::new(AtomicBool::new(false));
    let audio_failed = Arc::new(AtomicBool::new(false));
    let audio = match mix {
        Some(mix) => {
            let (tx, astop, failed, offset) = (tx.clone(), audio_stop.clone(), audio_failed.clone(), p.audio_offset_ms);
            let clock = (Instant::now(), qpc());
            Some(std::thread::Builder::new().name("engine-audio".into()).spawn(move || {
                if let Err(e) = run_audio(mix, tx, &astop, clock, offset) {
                    crate::log!("engine: sound stopped: {e:#}");
                }
                if !astop.load(Ordering::Relaxed) {
                    failed.store(true, Ordering::Relaxed);
                }
            })?)
        }
        None => None,
    };

    let period = 10_000_000f64 / fps as f64;
    let slot_at = |t: i64| ((t - origin) as f64 / period).round() as i64;
    let jump = fps as i64 * 2;
    let chunk_slots = (fps * p.segment_seconds.max(1)) as i64;
    let mut v = Video { enc, tx, stats, cut: &control.cut, spare, last: -1, last_repeated: false, chunk_start: 0, chunk_slots, size_hint: 64 * 1024 };
    // REC_ENGINE_TRACE=<file>: every frame from the screen, as "its time, how long
    // it took to reach us (both in microseconds), its slot, used or not".
    let mut trace = std::env::var_os("REC_ENGINE_TRACE").and_then(|f| File::options().create(true).append(true).open(f).ok()).map(BufWriter::new);
    let mut next = first;
    // When the screen last changed, and how many frames it has sent this stretch.
    let mut changed = Instant::now();
    let mut seen = 0u32;
    let mut reported = Instant::now();
    let result = (|| -> Result<End> {
        if next.is_none() {
            v.emit(0, true)?;
        }
        loop {
            if stop.load(Ordering::Relaxed) {
                return Ok(End::Stopped);
            }
            if capture.closed() {
                bail!("capture item closed");
            }
            if audio_failed.load(Ordering::Relaxed) {
                bail!("sound capture stopped");
            }
            // New frames from the screen. Each belongs to the slot nearest its time.
            while let Some(f) = next.take().or_else(|| capture.next()) {
                if (f.width & !1, f.height & !1) != (w, h) {
                    bail!("screen size changed");
                }
                changed = Instant::now();
                seen = seen.saturating_add(1);
                taps.service(capture, Some(&f));
                let t = stamp(&f);
                let s = slot_at(t);
                let slot = place(s, v.last, v.last_repeated);
                if let Some(tr) = trace.as_mut() {
                    use std::io::Write;
                    let _ = writeln!(tr, "{},{},{},{}", (t - origin) / 10, (qpc() - t) / 10, s, slot.is_some() as u8);
                }
                match slot {
                    None => {
                        stats.unused.fetch_add(1, Ordering::Relaxed);
                    }
                    Some(slot) => {
                        if v.last >= 0 && slot - v.last > jump {
                            bail!("capture clock jumped");
                        }
                        // Slots it skipped get the picture before it.
                        while v.last >= 0 && v.last + 1 < slot {
                            v.emit(v.last + 1, true)?;
                        }
                        capture.copy(&f, v.enc.texture(), w, h);
                        v.emit(slot, false)?;
                    }
                }
            }
            taps.service(capture, None);
            let limit = if seen >= BUSY { STILL } else { STILL_QUIET };
            if changed.elapsed() > limit && !control.keep_awake.load(Ordering::Relaxed) {
                return Ok(End::Still);
            }
            if reported.elapsed() > REPORT_EVERY {
                reported = Instant::now();
                let n = |a: &AtomicU64| a.load(Ordering::Relaxed);
                crate::log!("engine: {} pictures so far, {} of them repeats; {} screen frames not needed", n(&stats.pictures), n(&stats.repeated), n(&stats.unused));
            }
            // Nothing new on screen (Windows only sends a frame when something
            // changed): once a slot is LATE frames overdue, it repeats the last
            // picture. The slack is for frames that reach us late (a busy graphics
            // card); it costs nothing, since timestamps come from the slots.
            let due = ((qpc() - origin) as f64 / period - LATE).floor() as i64;
            if due - v.last > jump {
                bail!("capture clock jumped");
            }
            while v.last < due {
                v.emit(v.last + 1, true)?;
            }
            let deadline = origin + ((v.last as f64 + 1.0 + LATE) * period) as i64;
            let wait = ((deadline - qpc()).max(0) as u64 / 10).clamp(500, 100_000);
            capture.wait(Duration::from_micros(wait));
        }
    })();

    // Stop the sound, then let the writer finish what's queued and close the chunk.
    audio_stop.store(true, Ordering::Relaxed);
    if let Some(a) = audio {
        let _ = a.join();
    }
    drop(v);
    let written = writer.join().unwrap_or_else(|_| Err(anyhow::anyhow!("the chunk writer crashed")));
    let end = result?;
    *index = written?;
    Ok(end)
}

/// Mixes and encodes the sound; each AAC frame goes to the writer with its time.
fn run_audio(mix: Mix, tx: Sender<Msg>, stop: &AtomicBool, clock: (Instant, i64), offset_ms: i64) -> Result<()> {
    init_com();
    let channels = mix.channels() as usize;
    let tracks = channels / 2;
    let mut encoders = (0..tracks).map(|_| aac::Aac::new()).collect::<Result<Vec<_>>>()?;
    let mut counts = [0u64; 3];
    let mut track = Vec::new();
    let mut error = None;
    crate::audio::run_mixer(mix, stop, |start, samples| {
        // When sample 0 was heard, on the capture's clock; the user's offset and
        // the encoder's own delay are folded in.
        let since = start.duration_since(clock.0).as_nanos() as i64 / 100;
        let heard = clock.1 + since - crate::audio::HEARD_BEHIND.as_nanos() as i64 / 100 + offset_ms * 10_000
            - (aac::DELAY * 10_000_000 / crate::audio::RATE as u64) as i64;
        for (t, enc) in encoders.iter_mut().enumerate() {
            track.clear();
            for frame in samples.chunks_exact(channels) {
                track.extend_from_slice(&frame[t * 2..t * 2 + 2]);
            }
            let n = &mut counts[t];
            let mut sent = true;
            let r = enc.encode(&track, |frame| {
                sent &= tx.send(Msg::Audio { track: t, index: *n, start: heard, data: frame.to_vec() }).is_ok();
                *n += 1;
            });
            if let Err(e) = r {
                error = Some(e);
                return false;
            }
            if !sent {
                return false;
            }
        }
        true
    });
    error.map_or(Ok(()), Err)
}

/// Every timestamp starts this far in, like ffmpeg's MPEG-TS output (room for the
/// clock reference, and for sound that starts a hair before the first picture).
const OFFSET: u64 = ts::CLOCK * 14 / 10;
/// One AAC frame, in 90 kHz ticks.
const AAC_TICKS: u64 = ts::AAC_FRAME * ts::CLOCK / crate::audio::RATE as u64;
/// How long a picture waits for the sound up to its time before it's written anyway.
const AUDIO_PATIENCE: Duration = Duration::from_millis(700);

struct QueuedVideo {
    pts: u64,
    new_chunk: bool,
    wall: SystemTime,
    at: Instant,
    data: Vec<u8>,
}

struct Chunk {
    out: ts::Writer<BufWriter<File>>,
    /// When its last picture was captured: becomes the file's modified time (the
    /// buffer reads that as "when this chunk's footage ends").
    ended: SystemTime,
}

/// The writer thread: puts pictures and sound in time order and writes the chunks.
/// A picture waits until the sound up to its time has arrived (sound is always a
/// little behind: it's buffered ~80 ms before it's mixed), so every chunk holds
/// the sound that goes with its pictures and nothing else.
///
/// Returns the number the next chunk would have had.
fn write_chunks(rx: Receiver<Msg>, dir: &Path, start_index: u64, tracks: usize, fps: u32, origin: i64, spare: Sender<Vec<u8>>) -> Result<u64> {
    let mut index = start_index;
    let mut chunk: Option<Chunk> = None;
    let mut video: VecDeque<QueuedVideo> = VecDeque::new();
    let mut audio: VecDeque<(usize, u64, Vec<u8>)> = VecDeque::new();
    // Sound has arrived up to here, per track; and the first frame's timestamp.
    let mut heard = [0u64; 3];
    let mut audio_base: Option<i64> = None;
    // The next picture won't be earlier than this.
    let mut video_next = OFFSET;
    let frame_ticks = ts::CLOCK / fps as u64;

    let close = |c: Chunk| -> Result<()> {
        let file = c.out.finish()?.into_inner().map_err(|e| e.into_error())?;
        let _ = file.set_modified(c.ended);
        Ok(())
    };
    let mut open = true;
    while open {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Msg::Video { slot, new_chunk, wall, at, data }) => {
                let pts = OFFSET + (slot.max(0) as u64 * ts::CLOCK + fps as u64 / 2) / fps as u64;
                video.push_back(QueuedVideo { pts, new_chunk, wall, at, data });
            }
            Ok(Msg::Audio { track, index, start, data }) => {
                let base = *audio_base.get_or_insert(OFFSET as i64 + ((start - origin) * 9 + 500).div_euclid(1000));
                let pts = base + (index * AAC_TICKS) as i64;
                heard[track] = (pts + AAC_TICKS as i64).max(0) as u64;
                // Sound from before the first picture has nothing to go with.
                if pts + AAC_TICKS as i64 > OFFSET as i64 {
                    audio.push_back((track, pts.max(0) as u64, data));
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => open = false,
        }
        let heard_all = heard[..tracks].iter().copied().min().unwrap_or(u64::MAX);
        loop {
            let a = audio.front().map(|(_, pts, _)| *pts);
            let v = video.front().map(|f| f.pts);
            // Sound goes in up to the next picture's time (sound from exactly then
            // on belongs after it: in the next chunk, if that picture starts one).
            let write_audio = match (a, v) {
                (Some(a), Some(v)) => a < v,
                (Some(a), None) => a < video_next,
                _ => false,
            };
            if write_audio {
                let (track, pts, data) = audio.pop_front().unwrap();
                // (Before the first picture there's no chunk yet.)
                if let Some(c) = chunk.as_mut() {
                    c.out.audio(track, pts, &data)?;
                }
                continue;
            }
            let Some(f) = video.front() else { break };
            if !(tracks == 0 || heard_all >= f.pts || f.at.elapsed() > AUDIO_PATIENCE || !open) {
                break;
            }
            let f = video.pop_front().unwrap();
            if f.new_chunk || chunk.is_none() {
                if let Some(c) = chunk.take() {
                    close(c)?;
                    index += 1;
                }
                let path = dir.join(format!("seg_{index:08}.ts"));
                let file = File::create(&path).with_context(|| format!("creating {}", path.display()))?;
                chunk = Some(Chunk { out: ts::Writer::new(BufWriter::with_capacity(1 << 20, file), tracks), ended: f.wall });
            }
            let c = chunk.as_mut().unwrap();
            c.out.video(f.pts, f.new_chunk, &f.data)?;
            c.ended = f.wall;
            video_next = f.pts + frame_ticks;
            let _ = spare.send(f.data);
        }
        // Sound piling up with no pictures to go with (shouldn't happen): keep ~5 s.
        while audio.len() > 250 * tracks.max(1) {
            audio.pop_front();
        }
    }
    if let Some(c) = chunk.take() {
        close(c)?;
        index += 1;
    }
    Ok(index)
}

#[cfg(test)]
mod tests;
