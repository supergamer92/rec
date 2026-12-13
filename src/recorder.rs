//! Keeps the recording going, whoever does it: Rec's own engine (`engine`, on
//! NVIDIA cards) or an ffmpeg child (everything else, and the fallback if the
//! engine can't start). The rest of this is about the ffmpeg way.
//!
//! Pipeline: screen capture (frames stay in GPU memory as D3D11 textures) ->
//! hardware encoder (NVENC / AMF / QSV) -> 2s MPEG-TS chunks on disk. The CPU never
//! touches a raw frame on the NVENC/AMF path, which is the whole point.
//!
//! Capture is Windows.Graphics.Capture (`gfxcapture`, ffmpeg 8+) when available:
//! it keeps going through exclusive-fullscreen games, alt-tabs and mode switches.
//! Desktop Duplication (`ddagrab`) is the fallback; it dies with "access lost" on
//! every one of those, and each restart costs seconds of footage.

use crate::audio::{self, Mix};
use crate::buffer::Buffer;
use crate::config::Config;
use anyhow::{Result, bail};
use std::io::{BufRead, BufReader};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// Frames between capture and ffmpeg's reported frame count (in the encoder):
/// measured 3.1-3.9 at 1440p60 on NVENC p4.
const ENCODER_LAG_FRAMES: f64 = 3.5;
const ABOVE_NORMAL_PRIORITY_CLASS: u32 = 0x0000_8000;

pub fn ffmpeg_cmd(ffmpeg: &Path) -> Command {
    let mut c = Command::new(ffmpeg);
    c.creation_flags(CREATE_NO_WINDOW);
    c
}

pub fn find_ffmpeg(cfg: &Config) -> Result<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(p) = &cfg.ffmpeg_path {
        candidates.push(p.clone());
    }
    if let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) {
        candidates.push(dir.join("ffmpeg.exe"));
    }
    candidates.push(PathBuf::from("ffmpeg"));
    for c in candidates {
        if ffmpeg_cmd(&c).arg("-version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success()) {
            return Ok(c);
        }
    }
    bail!("ffmpeg not found. Put ffmpeg.exe next to rec.exe, install it on PATH, or set ffmpeg_path in config.toml")
}

/// Whether ffmpeg can use Windows.Graphics.Capture; set once by `init_capture`.
static WGC: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// Checks once whether this ffmpeg has `gfxcapture` (REC_CAPTURE=dda forces the old way).
pub fn init_capture(ffmpeg: &Path) {
    WGC.get_or_init(|| {
        if std::env::var("REC_CAPTURE").is_ok_and(|v| v.eq_ignore_ascii_case("dda")) {
            return false;
        }
        let ok = ffmpeg_cmd(ffmpeg)
            .args(["-hide_banner", "-h", "filter=gfxcapture"])
            .stderr(Stdio::null())
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("Filter gfxcapture"));
        crate::log!("capture: {}", if ok { "Windows.Graphics.Capture" } else { "Desktop Duplication" });
        ok
    });
}

/// A lavfi source for capture output `output` (adapter 0) at a steady `fps`, as
/// D3D11 frames; `area` = (x, y, w, h) on that monitor to capture just part of it.
pub(crate) fn grab(output: u32, fps: u32, cursor: bool, area: Option<(i32, i32, i32, i32)>) -> String {
    if WGC.get().copied().unwrap_or(false) {
        if let Some((hmon, mw, mh)) = crate::game::output_monitor(output) {
            let mut g = format!("gfxcapture=hmonitor={hmon}:max_framerate={fps}:capture_cursor={}:display_border=0", cursor as u8);
            if let Some((x, y, w, h)) = area {
                g += &format!(":crop_left={x}:crop_top={y}:crop_right={}:crop_bottom={}", (mw - x - w).max(0), (mh - y - h).max(0));
            }
            // It delivers frames only when the screen changes; even them out.
            return g + &format!(",fps={fps}");
        }
    }
    let mut g = format!("ddagrab=output_idx={output}:framerate={fps}:draw_mouse={}", cursor as u8);
    if let Some((x, y, w, h)) = area {
        g += &format!(":video_size={w}x{h}:offset_x={x}:offset_y={y}");
    }
    g
}

/// The `-i` source (a lavfi filter string) and the encoder args for a given encoder.
pub(crate) fn pipeline(cfg: &Config, encoder: &str, fps: u32, output: u32) -> (String, Vec<String>) {
    let grab = grab(output, fps, cfg.draw_mouse, None);
    let gop = (fps * cfg.segment_seconds).to_string();
    let q = cfg.quality.to_string();
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();

    if encoder.ends_with("_nvenc") {
        // NVENC eats D3D11 textures directly: zero-copy. No B-frames: their reorder
        // buffers doubled ffmpeg's memory (~680 -> ~340 MB at 1440p) for a few % of size.
        let mut a = s(&["-c:v", encoder, "-preset", "p4", "-tune", "hq", "-bf", "0", "-rc", "vbr", "-cq", &q, "-b:v", "0"]);
        a.extend(s(&["-g", &gop, "-forced-idr", "1"]));
        (grab, a)
    } else if encoder.ends_with("_amf") {
        // AMF also takes D3D11 textures directly.
        let a = s(&["-c:v", encoder, "-usage", "lowlatency", "-quality", "balanced", "-rc", "cqp",
            "-qp_i", &q, "-qp_p", &q, "-g", &gop]);
        (grab, a)
    } else if encoder.ends_with("_qsv") {
        let a = s(&["-c:v", encoder, "-preset", "faster", "-global_quality", &q, "-g", &gop]);
        (format!("{grab},hwmap=derive_device=qsv,format=qsv"), a)
    } else {
        // Software fallback: has to download frames to system RAM. Works anywhere, costs CPU.
        let a = s(&["-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency", "-crf", &q,
            "-pix_fmt", "yuv420p", "-g", &gop]);
        (format!("{grab},hwdownload,format=bgra"), a)
    }
}

/// Picks the first encoder that actually works on this machine.
pub fn detect_encoder(ffmpeg: &Path, cfg: &Config) -> String {
    if cfg.encoder != "auto" {
        return cfg.encoder.clone();
    }
    // Probe each encoder on a synthetic test image, NOT on screen capture: capture
    // can fail for unrelated reasons (a game switching to fullscreen right then),
    // which used to make every GPU encoder look broken and fall back to the CPU.
    for enc in ["h264_nvenc", "h264_amf", "h264_qsv"] {
        let ok = ffmpeg_cmd(ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "color=c=black:s=640x360:r=30"])
            .args(["-frames:v", "5", "-pix_fmt", "nv12", "-c:v", enc, "-f", "null", "-"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            return enc.to_string();
        }
        crate::log!("encoder {enc} not usable, trying next");
    }
    "libx264".into()
}

fn build_args(cfg: &Config, encoder: &str, output: u32, audio_channels: Option<u32>, buffer: &Buffer, start_number: u64) -> Vec<String> {
    let (input, venc) = pipeline(cfg, encoder, cfg.fps, output);
    let mut a: Vec<String> = vec!["-hide_banner".into(), "-loglevel".into(), "warning".into()];
    // Frame counts on stdout, so we can tell when capture really started (A/V sync).
    a.extend(["-progress", "pipe:1", "-stats_period", "0.25"].map(String::from));
    // Without audio, stdin isn't needed at all; with audio it carries the samples.
    if audio_channels.is_none() {
        a.push("-nostdin".into());
    }
    a.extend(["-f", "lavfi", "-i", &input].map(String::from));
    if let Some(ch) = audio_channels {
        a.extend(["-thread_queue_size", "4096", "-f", "f32le", "-ar"].map(String::from));
        a.extend([audio::RATE.to_string(), "-ac".into(), ch.to_string(), "-i".into(), "pipe:0".into()]);
    }
    a.extend(["-map", "0:v"].map(String::from));
    a.extend(venc);
    a.extend([
        "-force_key_frames".into(),
        format!("expr:gte(t,n_forced*{})", cfg.segment_seconds),
    ]);
    match audio_channels {
        Some(6) => {
            // Interleaved [mix, game, mic] -> three stereo tracks. Track 1 (the mix) is
            // what every player plays by default; editors can use the other two.
            a.extend([
                "-filter_complex".into(),
                "[1:a]asplit=3[a][b][c];[a]pan=stereo|c0=c0|c1=c1[mix];\
                 [b]pan=stereo|c0=c2|c1=c3[game];[c]pan=stereo|c0=c4|c1=c5[mic]"
                    .into(),
            ]);
            for t in ["[mix]", "[game]", "[mic]"] {
                a.extend(["-map".into(), t.into()]);
            }
            a.extend(["-c:a", "aac", "-b:a", "192k"].map(String::from));
        }
        Some(_) => a.extend(["-map", "1:a", "-c:a", "aac", "-b:a", "192k"].map(String::from)),
        None => {}
    }
    if audio_channels.is_some() {
        // The sound comes in audio::LEAD ahead (so ffmpeg never holds the capture back
        // waiting for it); take that off, plus the user's offset, as each packet is
        // written. A bitstream filter runs after ffmpeg's input pacing, so this shift
        // can't make the sound look late to it the way -itsoffset would.
        let shift = audio::LEAD.as_secs_f64() - cfg.audio_offset_ms as f64 / 1000.0;
        a.extend(["-bsf:a".into(), format!("setts=ts=TS-{shift:.4}/TB")]);
    }
    a.extend(["-f", "segment", "-segment_format", "mpegts", "-segment_time"].map(String::from));
    a.push(cfg.segment_seconds.to_string());
    a.extend(["-segment_start_number".into(), start_number.to_string()]);
    a.push(buffer.dir.join("seg_%08d.ts").to_string_lossy().into_owned());
    a
}

/// Should the built-in engine record (rather than an ffmpeg child)? It does
/// H.264 on NVIDIA cards; `engine = "ffmpeg"` (or REC_ENGINE=ffmpeg) turns it off.
pub fn native_engine(cfg: &Config, encoder: &str) -> bool {
    let off = |v: &str| v.eq_ignore_ascii_case("ffmpeg");
    encoder == "h264_nvenc" && !off(&cfg.engine) && !std::env::var("REC_ENGINE").is_ok_and(|v| off(&v)) && crate::engine::supported()
}

/// Whatever is doing the recording.
enum Runner {
    Ffmpeg(Child),
    Native(crate::engine::Engine),
}

impl Runner {
    /// Stops it. The engine finishes its last chunk; ffmpeg is cut off mid-chunk.
    fn kill(&mut self) {
        match self {
            Runner::Ffmpeg(child) => {
                let _ = child.kill();
                let _ = child.wait();
            }
            Runner::Native(engine) => engine.stop(),
        }
    }

    /// Why it ended, if it has ended by itself.
    fn exited(&mut self) -> Option<String> {
        match self {
            Runner::Ffmpeg(child) => match child.try_wait() {
                Ok(Some(st)) => Some(format!("ffmpeg exited ({st})")),
                Ok(None) => None,
                Err(e) => Some(format!("lost track of ffmpeg: {e}")),
            },
            Runner::Native(engine) => engine.finished(),
        }
    }

    /// Not recording because the screen is still (the engine does that itself).
    fn paused(&self) -> bool {
        matches!(self, Runner::Native(engine) if engine.paused())
    }
}

enum Restart {
    Failed(String),
    /// No game running (record_only_in_games): stop until one starts.
    Idle,
    /// Move the recording to this monitor.
    Switch(u32),
    /// The screen hasn't changed in a long while (see the watchdog).
    Still,
}

/// Decides when the recording should move to a game's monitor. A game has to hold
/// fullscreen there for two ticks (so a loading screen flicker doesn't count), and
/// alt-tabbing out doesn't move anything back: only the game closing does.
#[derive(Default)]
struct Follow {
    /// The game we moved for, and the candidate seen last tick.
    game: Option<u32>,
    seen: Option<(u32, u32)>,
}

impl Follow {
    fn tick(&mut self, current: u32, home: u32) -> Option<u32> {
        if let Some(g) = crate::game::fullscreen_foreground() {
            let Some(idx) = crate::game::output_index(g.monitor) else { return None };
            let cand = (g.pid, idx);
            let confirmed = self.seen == Some(cand);
            self.seen = Some(cand);
            if confirmed {
                self.game = Some(g.pid);
                if idx != current {
                    return Some(idx);
                }
            }
            return None;
        }
        self.seen = None;
        if self.game.is_some_and(|pid| !crate::game::alive(pid)) {
            self.game = None;
            if current != home {
                return Some(home);
            }
        }
        None
    }
}

/// Not recording because no game is running (record_only_in_games), or because
/// you paused Rec.
static PAUSED: AtomicBool = AtomicBool::new(false);
/// Paused by you, from the tray. Lasts until you turn it off or Rec quits.
static USER_PAUSED: AtomicBool = AtomicBool::new(false);

pub fn paused() -> bool {
    PAUSED.load(Ordering::Relaxed) || USER_PAUSED.load(Ordering::Relaxed)
}

pub fn user_paused() -> bool {
    USER_PAUSED.load(Ordering::Relaxed)
}

pub fn set_user_paused(on: bool) {
    USER_PAUSED.store(on, Ordering::Relaxed);
}

/// Why nothing is being recorded.
#[derive(Clone, Copy, PartialEq)]
enum Hold {
    /// You paused Rec.
    User,
    /// No game is running.
    Game,
}

/// Is a game running? One counts from when it's fullscreen and focused until its
/// process exits, plus a minute (so a game restarting, or the end of a match you
/// still want to clip after quitting, doesn't lose the buffer).
#[derive(Default)]
struct GameGate {
    pid: Option<u32>,
    last_seen: Option<Instant>,
}

impl GameGate {
    fn tick(&mut self) -> bool {
        let running = match crate::game::fullscreen_foreground() {
            Some(g) => {
                self.pid = Some(g.pid);
                true
            }
            None => self.pid.is_some_and(crate::game::alive),
        };
        if running {
            self.last_seen = Some(Instant::now());
        }
        self.last_seen.is_some_and(|t| t.elapsed() < Duration::from_secs(60))
    }
}

/// Keeps ffmpeg running: restarts it if it dies (resolution change, GPU reset, ...),
/// pumps audio into it, and trims the buffer. Returns when `stop` is set.
pub fn supervise(
    cfg: Config,
    ffmpeg: PathBuf,
    encoder: String,
    buffer: Arc<Buffer>,
    audio: Option<Mix>,
    job: Arc<crate::job::Job>,
    stop: Arc<AtomicBool>,
) {
    let mut fails = 0u32;
    // After a restart: (first chunk of the new run, last chunk of the old run).
    let mut pending_check: Option<(u64, u64)> = None;
    let seg = Duration::from_secs(cfg.segment_seconds as u64);
    // The monitor being recorded. Starts on the one in settings; with follow_game it
    // moves to whichever monitor a fullscreen game is on, and back once it closes.
    let mut output = cfg.monitor;
    let mut follow = Follow::default();
    let mut gate = GameGate::default();
    // The built-in engine, until it fails to start a few times in a row.
    let mut native = native_engine(&cfg, &encoder);
    let mut native_fails = 0u32;
    PAUSED.store(false, Ordering::Relaxed);
    // A recording you started always runs, whatever is paused.
    let held = |gate: &mut GameGate| {
        if buffer.recording().is_some() {
            None
        } else if user_paused() {
            Some(Hold::User)
        } else {
            (cfg.record_only_in_games && !gate.tick()).then_some(Hold::Game)
        }
    };
    let mut holding: Option<Hold> = None;
    while !stop.load(Ordering::Relaxed) {
        if let Some(hold) = held(&mut gate) {
            PAUSED.store(true, Ordering::Relaxed);
            if holding != Some(hold) {
                holding = Some(hold);
                let (why, state) = match hold {
                    Hold::User => ("paused from the tray", "paused"),
                    Hold::Game => ("no game running: recording paused", "waiting"),
                };
                crate::log!("{why}");
                // What's left is from before; a clip must not join it to what comes next.
                buffer.drop_before(buffer.next_index());
                crate::diag::set(crate::diag::Status { state: state.into(), ..Default::default() });
            }
            // Your own switch should answer quickly; looking for a game can take its time.
            std::thread::sleep(Duration::from_millis(if hold == Hold::User { 200 } else { 1000 }));
            continue;
        }
        PAUSED.store(false, Ordering::Relaxed);
        if let Some(hold) = holding.take() {
            crate::log!("{}", if hold == Hold::User { "pause is off: recording" } else { "game running: recording" });
        }
        let start_index = buffer.next_index();
        let capture_lost = Arc::new(AtomicBool::new(false));
        let feeder_stop = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        let mut runner = if native {
            let Some((hmon, width, height)) = crate::game::output_monitor(output) else {
                crate::log!("monitor {output} not found");
                output = cfg.monitor;
                std::thread::sleep(Duration::from_secs(2));
                continue;
            };
            let params = crate::engine::Params {
                hmon,
                fps: cfg.fps,
                cursor: cfg.draw_mouse,
                quality: cfg.quality,
                segment_seconds: cfg.segment_seconds,
                audio_offset_ms: cfg.audio_offset_ms,
            };
            let engine = crate::engine::Engine::start(params, buffer.dir.clone(), start_index, audio.clone());
            buffer.set_engine(Some(engine.control()));
            crate::log!("recording monitor {output} with the built-in engine");
            crate::diag::set(crate::diag::Status {
                state: "recording".into(),
                recorder: "engine".into(),
                encoder: encoder.clone(),
                monitor: output,
                width: width as u32,
                height: height as u32,
                fps: cfg.fps,
            });
            Runner::Native(engine)
        } else {
        buffer.recorded_by_ffmpeg();
        let args = build_args(&cfg, &encoder, output, audio.as_ref().map(Mix::channels), &buffer, start_index);
        let mut cmd = ffmpeg_cmd(&ffmpeg);
        cmd.creation_flags(CREATE_NO_WINDOW | ABOVE_NORMAL_PRIORITY_CLASS)
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(if audio.is_some() { Stdio::piped() } else { Stdio::null() });

        let mut child: Child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                crate::log!("failed to start ffmpeg: {e}");
                std::thread::sleep(Duration::from_secs(5));
                continue;
            }
        };
        job.assign(&child);
        crate::log!("recording monitor {output} with {encoder}");
        let (width, height) = crate::game::output_monitor(output).map_or((0, 0), |m| (m.1 as u32, m.2 as u32));
        crate::diag::set(crate::diag::Status {
            state: "recording".into(),
            recorder: "ffmpeg".into(),
            encoder: encoder.clone(),
            monitor: output,
            width,
            height,
            fps: cfg.fps,
        });

        if let Some(stderr) = child.stderr.take() {
            let lost = capture_lost.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    crate::log!("ffmpeg: {line}");
                    if line.contains("AcquireNextFrame failed") || line.contains("Error during demuxing") || line.contains("capture item closed") {
                        lost.store(true, Ordering::Relaxed);
                    }
                }
            });
        }
        // When the first frame was captured: from the first frame count ffmpeg
        // reports, minus the frames still inside the encoder (measured 3-4 at 60 fps
        // with these settings). Sound is lined up to it (see audio::run_feeder).
        // Each report arrives a little late (up to the report interval), so for a few
        // seconds the earliest estimate wins; the feeder pads the sound if it moves.
        let video_start: Arc<std::sync::Mutex<Option<Instant>>> = Arc::default();
        if let Some(stdout) = child.stdout.take() {
            let (vs, fps) = (video_start.clone(), cfg.fps.max(1) as f64);
            std::thread::spawn(move || {
                let mut first: Option<Instant> = None;
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    let Some(n) = line.strip_prefix("frame=").and_then(|v| v.trim().parse::<f64>().ok()) else { continue };
                    if n < 5.0 || first.is_some_and(|f| f.elapsed() > Duration::from_secs(4)) {
                        continue; // Keep reading (and discarding), or ffmpeg would stall on a full pipe.
                    }
                    first.get_or_insert_with(Instant::now);
                    let Some(est) = Instant::now().checked_sub(Duration::from_secs_f64((n + ENCODER_LAG_FRAMES) / fps)) else { continue };
                    let mut v = vs.lock().unwrap();
                    if v.is_none_or(|cur| est < cur) {
                        *v = Some(est);
                    }
                }
            });
        }
        if let (Some(mix), Some(stdin)) = (audio.clone(), child.stdin.take()) {
            let (fs, vs) = (feeder_stop.clone(), video_start.clone());
            std::thread::spawn(move || audio::run_feeder(mix, stdin, fs, vs));
        }
        Runner::Ffmpeg(child)
        };

        let ran_native = native;
        let mut last_tick = Instant::now();
        let mut newest = None;
        let mut progress_at = Instant::now();
        // When input first came after the last chunk (see the watchdog).
        let mut woke: Option<Instant> = None;
        let reason = loop {
            if stop.load(Ordering::Relaxed) {
                runner.kill();
                // ffmpeg's chunk was cut off mid-way; don't let a later session
                // (settings reload keeps the buffer) join a broken file. (The
                // engine finishes its chunk.)
                if let Some((_, p)) = buffer.segments().last().filter(|(i, _)| !native && *i >= start_index) {
                    let _ = std::fs::remove_file(p);
                }
                break None;
            }
            if let Some(why) = runner.exited() {
                break Some(Restart::Failed(why));
            }
            if capture_lost.load(Ordering::Relaxed) {
                runner.kill();
                break Some(Restart::Failed("screen capture was interrupted".into()));
            }
            if last_tick.elapsed() >= Duration::from_secs(1) {
                last_tick = Instant::now();
                buffer.cleanup();

                // Watchdog. When capture breaks (fullscreen switch, UAC prompt, GPU
                // reset: DXGI_ERROR_ACCESS_LOST) ffmpeg may keep running on audio alone
                // and stop producing chunks. If no new chunk shows up in time, restart.
                let n = buffer.segments().last().map(|(i, _)| *i);
                if n != newest || runner.paused() {
                    newest = n;
                    progress_at = Instant::now();
                    woke = None;
                }
                // This run's own chunks (`newest` starts at the previous run's last).
                let made = newest.is_some_and(|n| n >= start_index);
                let grace = if made { seg * 2 + Duration::from_secs(3) } else { Duration::from_secs(15) };
                // Windows.Graphics.Capture only sends a frame when something on screen
                // changes, so a still screen (you're away, or reading) makes no chunks
                // either. That's not a broken capture: restarting for it threw away
                // footage every ~13 s. So the clock only runs from the first keyboard or
                // mouse input after the last chunk (a moving cursor alone makes frames):
                // input and still nothing for that long means it really is stuck.
                // (The engine fills a still screen with repeats itself, and says so when
                // it pauses for a long one, so for it no chunks otherwise means stuck.)
                let wgc = !native && WGC.get().copied().unwrap_or(false);
                let since_input = Duration::from_millis(crate::winutil::ms_since_input() as u64);
                if woke.is_none() && since_input < progress_at.elapsed() {
                    woke = Instant::now().checked_sub(since_input);
                }
                let waited = if wgc { woke.map_or(Duration::ZERO, |w| w.elapsed()) } else { progress_at.elapsed() };
                // A long still is ended anyway, once: when the screen moves again, ffmpeg
                // would fill the whole gap with copies of the last frame and encode them
                // all at once, dropping live frames meanwhile. A fresh start (which just
                // waits for the first frame) has nothing to fill.
                let long_still = wgc && made && progress_at.elapsed() > Duration::from_secs(30);
                if long_still && waited <= grace {
                    runner.kill();
                    break Some(Restart::Still);
                }
                if progress_at.elapsed() > grace && waited > grace {
                    runner.kill();
                    break Some(Restart::Failed("capture stalled".into()));
                }

                if held(&mut gate).is_some() {
                    runner.kill();
                    break Some(Restart::Idle);
                }

                if cfg.follow_game {
                    if let Some(to) = follow.tick(output, cfg.monitor) {
                        runner.kill();
                        output = to;
                        break Some(Restart::Switch(to));
                    }
                }

                // First chunk after a restart is complete: if the resolution changed,
                // the older chunks can't be joined with the new ones, so drop them.
                if let Some((first, old_last)) = pending_check {
                    if newest.is_some_and(|n| n > first) {
                        // (ffmpeg takes ~1s to launch, so this runs here, not in the restart gap.)
                        let old_size = crate::buffer::video_size(&ffmpeg, &buffer.path_of(old_last));
                        let new_size = crate::buffer::video_size(&ffmpeg, &buffer.path_of(first));
                        if new_size.is_some() && old_size.is_some() && new_size != old_size {
                            crate::log!("resolution changed {old_size:?} -> {new_size:?}, dropping older buffer");
                            buffer.drop_before(first);
                        }
                        pending_check = None;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        };
        feeder_stop.store(true, Ordering::Relaxed);
        buffer.set_engine(None);
        drop(runner);

        if let Some(reason) = reason {
            let wait = match reason {
                Restart::Idle => Duration::ZERO,
                Restart::Still => {
                    crate::log!("screen still for 30s; capture waits for it to change");
                    Duration::ZERO
                }
                Restart::Switch(to) => {
                    crate::log!("game is on monitor {to}, switching");
                    Duration::ZERO
                }
                Restart::Failed(why) => {
                    // The engine not getting going (a driver it can't work with)
                    // mustn't mean no recording: ffmpeg takes over for this session.
                    if native {
                        native_fails = if started.elapsed() > Duration::from_secs(30) { 0 } else { native_fails + 1 };
                        if native_fails >= 3 {
                            crate::log!("the built-in engine keeps failing ({why}); recording through ffmpeg instead");
                            native = false;
                            // Its chunks and ffmpeg's don't join into one clip.
                            buffer.drop_before(buffer.next_index());
                        }
                    }
                    fails = if started.elapsed() > Duration::from_secs(30) { 1 } else { fails + 1 };
                    let wait = Duration::from_millis(if fails > 3 { 5000 } else { 300 });
                    crate::log!("{why}; restarting in {}ms", wait.as_millis());
                    wait
                }
            };
            // Keep the buffer: the clip you're about to take may be in it. The chunk
            // ffmpeg was writing when capture died may be truncated, so drop it.
            // (`native` may just have been turned off: `ran_native` is this run's.)
            if let Some(last) = buffer.segments().last().filter(|(i, _)| !ran_native && *i >= start_index) {
                let _ = std::fs::remove_file(&last.1);
            }
            if let Some((old_last, _)) = buffer.segments().last() {
                pending_check = Some((old_last + 1, *old_last));
            }
            std::thread::sleep(wait);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::process::Stdio;

    /// Captures a moment of the main screen and a cropped corner of it with whichever
    /// capture is available, and checks the frames come out at the right size.
    #[test]
    fn captures_the_screen_and_a_cropped_part() {
        let ffmpeg = std::path::Path::new("ffmpeg");
        super::init_capture(ffmpeg);
        let Some((_, w, h)) = crate::game::output_monitor(0) else { return };
        for (graph, size) in [
            (super::grab(0, 10, false, None), format!("{w}x{h}")),
            (super::grab(0, 10, false, Some((100, 50, 144, 96))), "144x96".to_string()),
        ] {
            let out = super::ffmpeg_cmd(ffmpeg)
                .args(["-hide_banner", "-f", "lavfi", "-i", &graph, "-frames:v", "3", "-f", "null", "-"])
                .stdout(Stdio::null())
                .output()
                .unwrap();
            let log = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{graph}\n{log}");
            assert!(log.contains(&size), "{graph}: expected {size}\n{log}");
        }
    }
}
