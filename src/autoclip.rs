//! Auto clipping: saves a round (or a fight) by itself when you get enough kills in
//! it. Which games, and how each one's kills are spotted: see `games`. Siege's
//! detector lives here and in `killfeed`:
//!
//! Rainbow Six Siege has no event API, so (like Medal) we look at the screen, and
//! every kill is double-checked (see `killfeed`): two of the red kill marker on the
//! crosshair, the "+100" in the score feed and the "Kill" under it must agree. While
//! Siege is the focused window we watch two small areas: the crosshair square (64x64
//! at 30 fps) and the score feed (4 looks a second, read with Windows' text
//! recognition). Their pictures come out of the frames the built-in recorder
//! already has (`engine::tap`); only when it isn't the one recording does each
//! area get an ffmpeg capture of its own. Nothing runs while Siege isn't focused.
//!
//! Kills in the same round make one clip, from `before` seconds before the first
//! kill to `after` seconds after the last. It's saved once the round is over (see
//! `Rounds`), and only if it had at least `min_kills`; until then the buffer keeps
//! that round's footage.

use crate::config::Config;
use crate::engine::tap;
use crate::job::Job;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{ClientToScreen, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetClientRect, PostThreadMessageW, WM_APP};

/// Posted to the main thread: wParam = clip seconds, lParam = number of kills.
pub const WM_AUTO_SAVE: u32 = WM_APP + 3;

/// Side of the analysed square after scaling.
const N: usize = 64;
const FPS: u32 = 30;

pub struct Shared {
    /// Recent detector frames + whether each was a "marker" frame, for tuning dumps.
    ring: Mutex<VecDeque<(bool, Vec<u8>)>>,
    pub active: AtomicBool,
    /// Name of the game the pending kills happened in (for the clip's file name).
    pub game: Mutex<String>,
    /// The game being watched for kills right now (the tray shows it).
    pub watching: Mutex<Option<&'static str>>,
}

/// When recent kills happened (wall clock), for the markers on saved clips and
/// recordings. Global, so a settings reload mid-recording keeps them.
static KILLS: Mutex<VecDeque<std::time::SystemTime>> = Mutex::new(VecDeque::new());

impl Shared {
    /// Kills seen in the last 6 hours (longer than any clip or recording).
    pub fn recent_kills(&self) -> Vec<std::time::SystemTime> {
        KILLS.lock().unwrap().iter().copied().collect()
    }

    fn note_kill(&self, at: Instant) {
        let when = std::time::SystemTime::now() - Instant::now().saturating_duration_since(at);
        let mut k = KILLS.lock().unwrap();
        k.push_back(when);
        let cutoff = std::time::SystemTime::now() - Duration::from_secs(6 * 3600);
        while k.front().is_some_and(|t| *t < cutoff) {
            k.pop_front();
        }
    }

    /// Save the last few seconds the detector saw, so the detector can be tuned on
    /// real footage. Kept small: 64x64 frames, newest 20 dumps only.
    pub fn dump(&self, tag: &str) {
        if !self.active.load(Ordering::Relaxed) {
            return;
        }
        let frames: Vec<(bool, Vec<u8>)> = self.ring.lock().unwrap().iter().cloned().collect();
        if frames.is_empty() {
            return;
        }
        let root = dump_root();
        let dir = root.join(format!("{} {tag}", chrono::Local::now().format("%Y-%m-%d %H-%M-%S")));
        if std::fs::create_dir_all(&dir).is_err() {
            return;
        }
        for (i, (hit, px)) in frames.iter().enumerate() {
            if let Ok(mut f) = std::fs::File::create(dir.join(format!("{i:03}{}.ppm", if *hit { "_hit" } else { "" }))) {
                let _ = write!(f, "P6\n{N} {N}\n255\n");
                let _ = f.write_all(px);
            }
        }
        let mut dirs: Vec<PathBuf> = std::fs::read_dir(&root).into_iter().flatten().flatten().map(|e| e.path()).collect();
        dirs.sort();
        for old in dirs.iter().rev().skip(20) {
            let _ = std::fs::remove_dir_all(old);
        }
    }
}

fn dump_root() -> PathBuf {
    crate::config::cache_dir().join("detect")
}

pub fn spawn(
    cfg: &Config,
    ffmpeg: PathBuf,
    buffer: Arc<crate::buffer::Buffer>,
    job: Arc<Job>,
    stop: Arc<AtomicBool>,
    main_thread: u32,
) -> Arc<Shared> {
    let shared = Arc::new(Shared {
        ring: Mutex::new(VecDeque::new()),
        active: AtomicBool::new(false),
        game: Mutex::new(String::new()),
        watching: Mutex::new(None),
    });
    if !cfg.auto_clip {
        return shared;
    }
    let s = shared.clone();
    let rounds = Rounds::new(cfg.auto_clip_min_kills, cfg.auto_clip_before, cfg.auto_clip_after);
    let monitor = cfg.monitor;
    std::thread::spawn(move || controller(s, ffmpeg, buffer, job, stop, main_thread, rounds, monitor));
    shared
}

/// Packs a round clip for `WM_AUTO_SAVE`'s wParam: its length and how many of the
/// newest seconds to leave off (it ends at the last kill, not when it's saved).
pub fn pack(seconds: u32, skip_end: u32) -> usize {
    (seconds.min(0xFFFF) | (skip_end.min(0xFFFF) << 16)) as usize
}

pub fn unpack(w: usize) -> (u32, u32) {
    ((w & 0xFFFF) as u32, ((w >> 16) & 0xFFFF) as u32)
}


/// What to do with a finished round.
#[derive(Debug, PartialEq)]
pub enum Due {
    /// Save `seconds` ending `skip_end` seconds ago.
    Save { seconds: u32, skip_end: u32, kills: u32 },
    /// Not enough kills.
    Skip { kills: u32 },
}

struct Play {
    first: Instant,
    last: Instant,
    kills: u32,
    won: Option<Instant>,
}

/// Groups kills into rounds (or fights) and says when one's clip is due: when the
/// game says the round is over ("Round Win" in Siege's score feed, CS2's round end),
/// after `gap` without a kill, or `max` after the first kill, and never before
/// `after` seconds past the last kill. `gap` and `max` depend on the game
/// (`games::Title::timing`).
pub struct Rounds {
    play: Option<Play>,
    min_kills: u32,
    before: u32,
    after: u32,
    gap: Duration,
    max: Duration,
}

impl Rounds {
    pub fn new(min_kills: u32, before: u32, after: u32) -> Rounds {
        let (gap, max) = crate::games::Title::Siege.timing();
        Rounds { play: None, min_kills: min_kills.max(1), before, after, gap, max }
    }

    /// Group kills the way `title` plays (rounds or fights).
    pub fn set_game(&mut self, title: crate::games::Title) {
        (self.gap, self.max) = title.timing();
    }

    pub fn kills(&self) -> u32 {
        self.play.as_ref().map_or(0, |p| p.kills)
    }

    /// A kill at `t`. If it starts a new round, the previous one is returned, due.
    pub fn kill(&mut self, t: Instant, now: Instant) -> Option<Due> {
        let new_round = self.play.as_ref().is_some_and(|p| {
            t.saturating_duration_since(p.last) > self.gap || p.won.is_some_and(|w| t.saturating_duration_since(w) > Duration::from_secs(20))
        });
        let due = if new_round { self.close(now) } else { None };
        let p = self.play.get_or_insert(Play { first: t, last: t, kills: 0, won: None });
        p.first = p.first.min(t);
        p.last = p.last.max(t);
        p.kills += 1;
        due
    }

    /// "Round Win" showed up in the score feed.
    pub fn round_won(&mut self, now: Instant) {
        if let Some(p) = &mut self.play {
            p.won.get_or_insert(now);
        }
    }

    /// Call regularly: the current round, if it's over.
    pub fn tick(&mut self, now: Instant) -> Option<Due> {
        let p = self.play.as_ref()?;
        if now < p.last + Duration::from_secs(self.after as u64) {
            return None; // the clip's end isn't recorded yet
        }
        let won = p.won.is_some_and(|w| now >= w + Duration::from_secs(2));
        let quiet = now.saturating_duration_since(p.last) >= self.gap;
        let long = now.saturating_duration_since(p.first) >= self.max;
        if won || quiet || long { self.close(now) } else { None }
    }

    fn close(&mut self, now: Instant) -> Option<Due> {
        let p = self.play.take()?;
        if p.kills < self.min_kills {
            return Some(Due::Skip { kills: p.kills });
        }
        let start = now.saturating_duration_since(p.first).as_secs_f32() + self.before as f32;
        let end = now.saturating_duration_since(p.last).as_secs_f32() - self.after as f32;
        Some(Due::Save { seconds: start.ceil() as u32, skip_end: end.max(0.0) as u32, kills: p.kills })
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
struct Region {
    title: crate::games::Title,
    /// The game's picture (x, y, width, height), relative to its monitor.
    client: (i32, i32, i32, i32),
    x: i32,
    y: i32,
    side: i32,
    /// Capture index of the monitor Siege is on (None: not on the main GPU's outputs).
    output: Option<u32>,
    /// The score feed (x, y, width, height), relative to the monitor.
    feed: (i32, i32, i32, i32),
    /// The right end of the kill feed, likewise.
    rows: (i32, i32, i32, i32),
    /// Where kill-feed rows end (x, relative to the monitor).
    row_end: i32,
    /// The game's height, in pixels.
    height: i32,
}

/// Where a watcher's pictures of the screen come from.
enum Feed {
    /// The recorder's own frames (`engine::tap`): no second capture of the screen.
    Tap(tap::Handle),
    /// An ffmpeg with a screen capture of its own, when the built-in recorder
    /// isn't the one recording. With a monitor: only because the recorder wasn't
    /// up yet when this started, and its frames are the better source once it is.
    Process(Child, Option<isize>),
}

impl Feed {
    fn exited(&mut self) -> bool {
        match self {
            Feed::Tap(h) => h.ended(),
            Feed::Process(c, _) => matches!(c.try_wait(), Ok(Some(_))),
        }
    }

    fn stop(&mut self) {
        match self {
            Feed::Tap(h) => h.stop(),
            Feed::Process(c, _) => {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }

    /// Runs its own capture, and no longer needs to.
    fn outdated(&self) -> bool {
        matches!(self, Feed::Process(_, Some(hmon)) if tap::recording(*hmon))
    }
}

struct Detector {
    main: Feed,
    /// Captures the score feed for the kill double check (None: crosshair only).
    feed: Option<Feed>,
    region: Region,
    started: Instant,
}

impl Detector {
    fn stop(mut self) {
        for f in std::iter::once(&mut self.main).chain(self.feed.as_mut()) {
            f.stop();
        }
    }
}

/// What the watchers report to the controller.
pub(crate) enum Signal {
    /// The red marker flashed on the crosshair (any length).
    Flash(Instant),
    /// A marker flash shaped like a kill on its own (crosshair-only fallback).
    Marker(Instant),
    /// One look at the score feed, and whether it said "Round Win".
    Look(Instant, Vec<crate::killfeed::Seen>, bool),
    /// New enemy rows in the kill feed (yours or a teammate's).
    Rows(Instant, usize),
    /// Kills of yours that another game's watcher saw (`games`), and how.
    Kills(Instant, u32, &'static str),
    /// The game says the round is over (CS2).
    RoundOver,
}


#[allow(clippy::too_many_arguments)]
fn controller(
    shared: Arc<Shared>,
    ffmpeg: PathBuf,
    buffer: Arc<crate::buffer::Buffer>,
    job: Arc<Job>,
    stop: Arc<AtomicBool>,
    main_thread: u32,
    mut rounds: Rounds,
    monitor: u32,
) {
    let (tx, rx): (Sender<Signal>, Receiver<Signal>) = channel();
    let mut det: Option<Detector> = None;
    // The double check needs Windows' text recognition; without it (very old
    // Windows, no OCR language installed) fall back to the crosshair marker alone.
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
    }
    let can_read = match crate::killfeed::Reader::new() {
        Ok(_) => true,
        Err(e) => {
            crate::log!("auto clip: {e:#}; using the crosshair marker alone");
            false
        }
    };
    let epoch = Instant::now();
    let secs = |t: Instant| t.saturating_duration_since(epoch).as_secs_f32();
    let mut tracker = crate::killfeed::Tracker::default();
    let mut unpin_at: Option<Instant> = None;
    let finish = |due: Due, unpin_at: &mut Option<Instant>| match due {
        Due::Save { seconds, skip_end, kills } => {
            crate::log!("auto clip: round over, {kills} kills, saving {seconds}s (ending {skip_end}s ago)");
            unsafe { PostThreadMessageW(main_thread, WM_AUTO_SAVE, pack(seconds, skip_end), kills as isize) };
            // Let the save pick up its chunks before they may go.
            *unpin_at = Some(Instant::now() + Duration::from_secs(40));
        }
        Due::Skip { kills } => {
            crate::log!("auto clip: round over, {kills} kill(s), not enough to save");
            *unpin_at = Some(Instant::now());
        }
    };
    // "Long ago" (Instant counts from boot, so this can't go below it: right after
    // Windows starts, an hour ago is before the clock began).
    let ago = |s: u64| Instant::now().checked_sub(Duration::from_secs(s)).unwrap_or_else(Instant::now);
    let mut last_seen = ago(3600);
    let mut retry_at = Instant::now();
    // Detector runs that died right after starting, in a row. Exclusive-fullscreen
    // games break screen capture (DXGI access lost) on every alt-tab or mode switch,
    // so retry quickly at first: every second away from the crosshair is a kill missed.
    let mut fast_fails = 0u32;
    let mut last_check = ago(10);
    // Counter-Strike 2 reports kills itself (once its config file is in place).
    let mut cs2_ready = crate::cs2::install();
    crate::cs2::serve(tx.clone());

    while !stop.load(Ordering::Relaxed) {
        let kills: Vec<(Instant, String)> = match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(Signal::Flash(t)) => {
                tracker.marker(secs(t));
                Vec::new()
            }
            Ok(Signal::Marker(t)) if !reading(&det) => vec![(t, "crosshair marker".into())],
            Ok(Signal::Marker(_)) => Vec::new(),
            Ok(Signal::Rows(t, n)) => {
                for _ in 0..n {
                    tracker.row(secs(t));
                }
                Vec::new()
            }
            Ok(Signal::Look(t, seen, won)) => {
                if won {
                    rounds.round_won(Instant::now());
                }
                tracker
                .feed_detailed(secs(t), seen)
                .into_iter()
                .map(|(k, how)| (epoch + Duration::from_secs_f32(k), how))
                .collect()
            }
            Ok(Signal::Kills(t, n, how)) => {
                if let Some(title) = crate::games::Title::from_name(how) {
                    rounds.set_game(title);
                }
                (0..n).map(|_| (t, how.to_string())).collect()
            }
            Ok(Signal::RoundOver) => {
                rounds.round_won(Instant::now());
                Vec::new()
            }
            Err(RecvTimeoutError::Timeout) => Vec::new(),
            Err(RecvTimeoutError::Disconnected) => unreachable!("we hold a sender"),
        };
        for (t, how) in kills {
            let now = Instant::now();
            if let Some(due) = rounds.kill(t, now) {
                finish(due, &mut unpin_at);
            }
            if rounds.kills() == 1 {
                // Keep this round's footage until its clip is saved.
                buffer.pin_back(now.saturating_duration_since(t).as_secs() as u32 + rounds.before + 2);
            }
            if let Some(g) = crate::winutil::foreground_app() {
                *shared.game.lock().unwrap() = g;
            }
            shared.note_kill(t);
            crate::log!("auto clip: kill ({how}), {} this round", rounds.kills());
            let s = shared.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(1500)); // include the marker fading out
                s.dump("kill");
            });
        }

        if let Some(due) = rounds.tick(Instant::now()) {
            finish(due, &mut unpin_at);
        }
        if unpin_at.is_some_and(|u| Instant::now() >= u) && rounds.kills() == 0 {
            buffer.unpin();
            unpin_at = None;
        }

        // Look every second while watching; while not (or after a capture drop), look
        // every 250ms so the detector is back as soon as possible.
        let every = if det.is_some() { Duration::from_secs(1) } else { Duration::from_millis(250) };
        if last_check.elapsed() < every {
            continue;
        }
        last_check = Instant::now();

        // Is a game we know focused? Then make sure a detector watches it.
        let target = focused_game();
        if let Some(r) = target {
            last_seen = Instant::now();
            if r.title == crate::games::Title::Cs2 && !cs2_ready {
                cs2_ready = crate::cs2::install(); // installed since Rec started
            }
        }
        // CS2 needs no screen watching.
        let target = target.filter(|r| r.title != crate::games::Title::Cs2);
        if let Some(d) = &mut det {
            let exited = d.main.exited() || d.feed.as_mut().is_some_and(Feed::exited);
            let moved = target.is_some_and(|r| r != d.region) || d.main.outdated() || d.feed.as_ref().is_some_and(Feed::outdated);
            let idle = last_seen.elapsed() > Duration::from_secs(15);
            if exited || moved || idle {
                if exited && d.started.elapsed() < Duration::from_secs(5) {
                    fast_fails += 1;
                    retry_at = Instant::now() + Duration::from_millis(if fast_fails > 5 { 5000 } else { 500 });
                } else {
                    fast_fails = 0;
                }
                if exited {
                    crate::log!("auto clip: detector capture stopped, restarting");
                }
                let d = det.take().unwrap();
                let name = d.region.title.name();
                d.stop();
                shared.active.store(false, Ordering::Relaxed);
                *shared.watching.lock().unwrap() = None;
                if idle {
                    crate::log!("auto clip: {name} not focused, detector stopped");
                }
            }
        }
        if let (None, Some(region)) = (&det, target) {
            if Instant::now() >= retry_at {
                let started = match region.title.watcher() {
                    None => start_detector(&ffmpeg, &job, region, monitor, can_read, tx.clone(), shared.clone()),
                    Some(w) => start_watch(&ffmpeg, &job, region, monitor, w, tx.clone()),
                };
                match started {
                    Some(d) => {
                        let how = match (region.title, d.feed.is_some()) {
                            (crate::games::Title::Siege, true) => " (crosshair + score feed)",
                            (crate::games::Title::Siege, false) => " (crosshair only)",
                            _ => " (kill feed)",
                        };
                        let from = if matches!(d.main, Feed::Tap(_)) { ", from the recorder's own frames" } else { "" };
                        crate::log!("auto clip: watching {} {region:?}{how}{from}", region.title.name());
                        rounds.set_game(region.title);
                        if region.title != crate::games::Title::Siege {
                            // The tuning dumps are Siege crosshair frames only.
                            shared.ring.lock().unwrap().clear();
                        }
                        shared.active.store(true, Ordering::Relaxed);
                        *shared.watching.lock().unwrap() = Some(region.title.name());
                        det = Some(d);
                    }
                    None => retry_at = Instant::now() + Duration::from_secs(10),
                }
            }
        }
    }
    if let Some(d) = det {
        d.stop();
    }
    shared.active.store(false, Ordering::Relaxed);
    *shared.watching.lock().unwrap() = None;
}

/// Is the score feed being read (so kills need the double check)?
fn reading(det: &Option<Detector>) -> bool {
    det.as_ref().is_some_and(|d| d.feed.is_some())
}

/// Where the focused game's picture is (if it's one we clip kills in), relative to
/// its monitor; for Siege also its crosshair and feeds.
fn focused_game() -> Option<Region> {
    let (hwnd, stem) = crate::winutil::foreground_exe()?;
    let title = crate::games::Title::from_exe(&stem)?;
    unsafe {
        let mut rc: RECT = std::mem::zeroed();
        if GetClientRect(hwnd as HWND, &mut rc) == 0 || rc.bottom < 200 {
            return None;
        }
        let mut center = POINT { x: rc.right / 2, y: rc.bottom / 2 };
        ClientToScreen(hwnd as HWND, &mut center);
        let mut origin = POINT { x: 0, y: 0 };
        ClientToScreen(hwnd as HWND, &mut origin);
        let mon = MonitorFromWindow(hwnd as HWND, MONITOR_DEFAULTTONEAREST);
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(mon, &mut mi) == 0 {
            return None;
        }
        let side = ((rc.bottom as f32 * 0.10) as i32 / 2 * 2).max(64);
        let m = mi.rcMonitor;
        let x = (center.x - m.left - side / 2).clamp(0, (m.right - m.left - side).max(0));
        let y = (center.y - m.top - side / 2).clamp(0, (m.bottom - m.top - side).max(0));
        let (mw, mh) = (m.right - m.left, m.bottom - m.top);
        let place = |(fx, fy, fw, fh): (i32, i32, i32, i32)| {
            ((origin.x - m.left + fx).clamp(0, (mw - fw).max(0)), (origin.y - m.top + fy).clamp(0, (mh - fh).max(0)), fw, fh)
        };
        Some(Region {
            title,
            client: (origin.x - m.left, origin.y - m.top, rc.right, rc.bottom),
            x,
            y,
            side,
            output: crate::game::output_index(mon as isize),
            feed: place(crate::killfeed::region(rc.right, rc.bottom)),
            rows: place(crate::killfeed::feed_region(rc.right, rc.bottom)),
            row_end: origin.x - m.left + rc.right / 2 + (crate::killfeed::ROW_END * rc.bottom as f32) as i32,
            height: rc.bottom,
        })
    }
}

fn start_detector(
    ffmpeg: &Path,
    job: &Job,
    r: Region,
    monitor: u32,
    read_feed: bool,
    tx: Sender<Signal>,
    shared: Arc<Shared>,
) -> Option<Detector> {
    let output = r.output.unwrap_or(monitor);
    let (mut out, main) = frames(ffmpeg, job, output, (r.x, r.y, r.side, r.side), FPS, Some(N))
        .map_err(|e| crate::log!("auto clip: can't start detector: {e}"))
        .ok()?;
    let flashes = tx.clone();
    std::thread::spawn(move || {
        let mut frame = vec![0u8; N * N * 3];
        let mut state = Debounce::default();
        while out.read_exact(&mut frame).is_ok() {
            let hit = is_marker(&frame);
            {
                let mut ring = shared.ring.lock().unwrap();
                if ring.len() >= FPS as usize * 4 {
                    ring.pop_front();
                }
                ring.push_back((hit, frame.clone()));
            }
            if hit && state.run == 0 {
                let _ = flashes.send(Signal::Flash(Instant::now()));
            }
            if let Some(t) = state.feed(hit) {
                let _ = flashes.send(Signal::Marker(t));
            }
        }
    });

    let feed = read_feed.then(|| start_feed(ffmpeg, job, output, &r, tx)).flatten();
    Some(Detector { main, feed, region: r, started: Instant::now() })
}

/// Pictures of `area` (x, y, width, height) of capture output `output`, `fps` a
/// second, as one stream of bytes: BGRA, or with `shrink` that many pixels square
/// of RGB. From the recorder's frames when the built-in engine is recording that
/// monitor; otherwise from an ffmpeg capturing it a second time.
fn frames(ffmpeg: &Path, job: &Job, output: u32, area: (i32, i32, i32, i32), fps: u32, shrink: Option<usize>) -> std::io::Result<(Box<dyn Read + Send>, Feed)> {
    let mut later = None;
    if let Some((hmon, _, _)) = crate::game::output_monitor(output) {
        let a = tap::Area { x: area.0, y: area.1, w: area.2.max(0) as u32, h: area.3.max(0) as u32 };
        match tap::open(hmon, a, fps, shrink.map(|n| n as u32)) {
            Some((tap, handle)) => return Ok((Box::new(tap), Feed::Tap(handle))),
            None => later = (!tap::recording(hmon)).then_some(hmon),
        }
    }
    let mut graph = format!("{},hwdownload,format=bgra", crate::recorder::grab(output, fps, false, Some(area)));
    if let Some(n) = shrink {
        graph += &format!(",scale={n}:{n}:flags=area,format=rgb24");
    }
    let mut child = crate::recorder::ffmpeg_cmd(ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", &graph, "-f", "rawvideo", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    job.assign(&child);
    let out = child.stdout.take().ok_or_else(|| std::io::Error::other("no pipe from ffmpeg"))?;
    Ok((Box::new(out), Feed::Process(child, later)))
}

/// Watches another game (`games`): one capture of its watcher's area, looked at
/// `Watch::fps` times a second.
fn start_watch(ffmpeg: &Path, job: &Job, r: Region, monitor: u32, mut watch: Box<dyn crate::games::Watch>, tx: Sender<Signal>) -> Option<Detector> {
    let output = r.output.unwrap_or(monitor);
    let (cx, cy, cw, ch) = r.client;
    let (ax, ay, aw, ah) = watch.area(cw, ch);
    // On the monitor, kept inside it.
    let (x, y) = ((cx + ax).max(0), (cy + ay).max(0));
    let fps = watch.fps();
    let (mut out, main) = frames(ffmpeg, job, output, (x, y, aw, ah), fps, None)
        .map_err(|e| crate::log!("auto clip: can't watch {}: {e}", r.title.name()))
        .ok()?;
    let name = r.title.name();
    std::thread::spawn(move || {
        unsafe {
            // Some watchers read text (Windows' OCR needs COM).
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        }
        let (w, h) = (aw as usize, ah as usize);
        let mut frame = vec![0u8; w * h * 4];
        let start = Instant::now();
        while out.read_exact(&mut frame).is_ok() {
            let now = Instant::now();
            let n = watch.look(&frame, w, h, ch as f32, now.duration_since(start).as_secs_f32());
            if n > 0 && tx.send(Signal::Kills(now, n, name)).is_err() {
                break;
            }
        }
    });
    Some(Detector { main, feed: None, region: r, started: Instant::now() })
}

/// Watches Siege's score feed and kill feed `killfeed::RATE` times a second, in one
/// capture of the area around both: reads the score feed, and looks for new enemy
/// rows in the kill feed (by shape and colour, which costs about a millisecond).
fn start_feed(ffmpeg: &Path, job: &Job, output: u32, r: &Region, tx: Sender<Signal>) -> Option<Feed> {
    let (a, b) = (r.feed, r.rows);
    let (x, y) = (a.0.min(b.0), a.1.min(b.1));
    let w = ((a.0 + a.2).max(b.0 + b.2) - x) / 2 * 2;
    let h = ((a.1 + a.3).max(b.1 + b.3) - y) / 2 * 2;
    let (mut out, feed) = frames(ffmpeg, job, output, (x, y, w, h), crate::killfeed::RATE, None)
        .map_err(|e| crate::log!("auto clip: can't watch the score feed: {e}"))
        .ok()?;
    let game_h = r.height as f32;
    let row_end = (r.row_end - b.0) as f32;
    // Each area's place inside the capture.
    let inner = |(ix, iy, iw, ih): (i32, i32, i32, i32)| {
        let (ix, iy) = ((ix - x).max(0) as usize, (iy - y).max(0) as usize);
        (ix, iy, (iw as usize).min(w as usize - ix), (ih as usize).min(h as usize - iy))
    };
    let (sa, ra) = (inner(a), inner(b));
    std::thread::spawn(move || {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        }
        let reader = match crate::killfeed::Reader::new() {
            Ok(r) => r,
            Err(e) => return crate::log!("auto clip: {e:#}"),
        };
        let (w, h) = (w as usize, h as usize);
        let mut frame = vec![0u8; w * h * 4];
        let crop = |frame: &[u8], (cx, cy, cw, ch): (usize, usize, usize, usize)| -> Vec<u8> {
            let mut out = Vec::with_capacity(cw * ch * 4);
            for row in cy..cy + ch {
                out.extend_from_slice(&frame[(row * w + cx) * 4..(row * w + cx + cw) * 4]);
            }
            out
        };
        let mut rows = crate::killfeed::Rows::default();
        while out.read_exact(&mut frame).is_ok() {
            let now = Instant::now();
            let new = rows.look(&crate::killfeed::enemy_rows(&crop(&frame, ra), ra.2, ra.3, game_h, row_end));
            if new > 0 && tx.send(Signal::Rows(now, new)).is_err() {
                break;
            }
            let (seen, won) = match reader.look(&crop(&frame, sa), sa.2 as u32, sa.3 as u32) {
                Ok(look) => (crate::killfeed::entries(&look), look.lines.iter().any(|l| crate::killfeed::is_round_win(&l.text))),
                Err(e) => {
                    crate::log!("auto clip: reading the score feed failed: {e:#}");
                    continue;
                }
            };
            if tx.send(Signal::Look(now, seen, won)).is_err() {
                break;
            }
        }
    });
    Some(feed)
}

/// Debug: runs a recorded video through the detector exactly as live play would go:
/// the crosshair square (10% of the height, centred, like `siege_region`) at 15 fps,
/// scaled to 64x64, `is_marker` per frame, `Debounce` into kills, then the same
/// merge rule as `controller` (kills within `after` s join one clip).
#[cfg(debug_assertions)]
pub fn simulate_file(ffmpeg: &Path, video: &Path, dump: Option<&Path>) -> anyhow::Result<Vec<f32>> {
    let probe = std::process::Command::new(ffmpeg.with_file_name("ffprobe.exe"))
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=height,width", "-of", "csv=p=0"])
        .arg(video)
        .output()?;
    let dims = String::from_utf8_lossy(&probe.stdout);
    let mut it = dims.trim().split(',').map(|v| v.parse::<i32>().unwrap_or(0));
    let (w, h) = (it.next().unwrap_or(0), it.next().unwrap_or(0));
    anyhow::ensure!(w > 0 && h > 0, "couldn't read the video size");
    let side = ((h as f32 * 0.10) as i32 / 2 * 2).max(64);
    let (x, y) = ((w - side) / 2, (h - side) / 2);
    let fps: u32 = std::env::var("REC_DET_FPS").ok().and_then(|v| v.parse().ok()).unwrap_or(FPS);
    let vf = format!("fps={fps},crop={side}:{side}:{x}:{y},scale={N}:{N}:flags=area,format=rgb24");
    let mut child = crate::recorder::ffmpeg_cmd(ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(video)
        .args(["-vf", &vf, "-f", "rawvideo", "-"])
        .stdout(Stdio::piped())
        .spawn()?;
    let mut out = child.stdout.take().unwrap();
    let mut frame = vec![0u8; N * N * 3];
    let mut state = Debounce::default();
    let (mut i, mut hits, mut line) = (0usize, 0usize, String::new());
    let mut kills: Vec<f32> = Vec::new();
    let mut flashes: Vec<f32> = Vec::new();
    let mut run_start = 0usize;
    if let Some(d) = dump {
        std::fs::create_dir_all(d)?;
    }
    while out.read_exact(&mut frame).is_ok() {
        let hit = is_marker(&frame);
        if hit {
            if state.run == 0 {
                run_start = i;
                flashes.push(i as f32 / fps as f32);
            }
            hits += 1;
            if let Some(d) = dump {
                let mut f = std::fs::File::create(d.join(format!("{i:05}.ppm")))?;
                write!(f, "P6
{N} {N}
255
")?;
                f.write_all(&frame)?;
            }
        }
        line.push(if hit { '#' } else { '.' });
        if state.feed(hit).is_some() {
            kills.push(run_start as f32 / fps as f32);
        }
        i += 1;
    }
    let _ = child.wait();
    println!("{} ({w}x{h}, crosshair square {side}px, {fps} fps): {:.1}s, {i} frames, {hits} marker frames", video.display(), i as f32 / fps as f32);
    for (n, chunk) in line.as_bytes().chunks(fps as usize * 10).enumerate() {
        println!("  {:>4}s {}", n * 10, String::from_utf8_lossy(chunk));
    }
    println!("  marker flashes at {:?}", flashes.iter().map(|t| (t * 10.0).round() / 10.0).collect::<Vec<_>>());
    let _ = kills;
    Ok(flashes)
}

/// Turns per-frame "marker visible" into kill events. The kill marker is a short
/// flash; anything red that stays on the crosshair (a red-dot or ACOG reticle, a red
/// wall) lasts much longer and is ignored. Fires when a flash ends.
#[derive(Default)]
struct Debounce {
    run: u32,
    run_start: Option<Instant>,
}

impl Debounce {
    const MIN_FRAMES: u32 = 2; // ~130 ms
    const MAX_FRAMES: u32 = FPS * 2; // 2 s

    fn feed(&mut self, hit: bool) -> Option<Instant> {
        if hit {
            if self.run == 0 {
                self.run_start = Some(Instant::now());
            }
            self.run += 1;
            return None;
        }
        let run = std::mem::take(&mut self.run);
        let start = self.run_start.take();
        (Self::MIN_FRAMES..=Self::MAX_FRAMES).contains(&run).then_some(start).flatten()
    }
}

/// Is there a red X or + centred in this frame (64x64 RGB)?
pub fn is_marker(px: &[u8]) -> bool {
    let half = N as f32 / 2.0;
    // [shape][quadrant/arm] red pixel counts, for X (diagonals) and + (axes).
    let mut arms = [[0u32; 4]; 2];
    let mut in_band = [0u32; 2];
    let mut red_total = 0u32;
    for y in 0..N {
        for x in 0..N {
            let i = (y * N + x) * 3;
            let (r, g, b) = (px[i] as i32, px[i + 1] as i32, px[i + 2] as i32);
            if !(r >= 140 && r - g.max(b) >= 75) {
                continue;
            }
            red_total += 1;
            let dx = (x as f32 + 0.5 - half) / half;
            let dy = (y as f32 + 0.5 - half) / half;
            let rad = (dx * dx + dy * dy).sqrt();
            if !(0.08..=1.0).contains(&rad) {
                continue;
            }
            if (dx.abs() - dy.abs()).abs() < 0.16 {
                in_band[0] += 1;
                arms[0][(dx > 0.0) as usize + 2 * (dy > 0.0) as usize] += 1;
            }
            if dx.abs() < 0.11 || dy.abs() < 0.11 {
                in_band[1] += 1;
                let arm = if dx.abs() < dy.abs() { (dy > 0.0) as usize } else { 2 + (dx > 0.0) as usize };
                arms[1][arm] += 1;
            }
        }
    }
    if red_total as usize > N * N / 4 {
        return false; // a red surface, not a marker
    }
    (0..2).any(|s| {
        let band = in_band[s];
        arms[s].iter().all(|&a| a >= 3) && band >= 16 && (red_total - band) * 2 <= band
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canvas() -> Vec<u8> {
        // Grey-ish game scene with some noise.
        (0..N * N * 3).map(|i| (60 + (i * 7919 % 50)) as u8).collect()
    }
    fn red(px: &mut [u8], x: usize, y: usize) {
        let i = (y * N + x) * 3;
        px[i..i + 3].copy_from_slice(&[230, 40, 40]);
    }

    #[test]
    fn detects_red_x() {
        let mut px = canvas();
        for d in 6..24 {
            for t in 0..2 {
                let c = N / 2;
                red(&mut px, c + d + t, c + d);
                red(&mut px, c - d - t, c + d);
                red(&mut px, c + d + t, c - d);
                red(&mut px, c - d - t, c - d);
            }
        }
        assert!(is_marker(&px));
    }

    #[test]
    fn detects_red_plus() {
        let mut px = canvas();
        let c = N / 2;
        for d in 6..22 {
            for t in 0..2 {
                red(&mut px, c + d, c + t);
                red(&mut px, c - d, c + t);
                red(&mut px, c + t, c + d);
                red(&mut px, c + t, c - d);
            }
        }
        assert!(is_marker(&px));
    }

    #[test]
    fn ignores_red_dot_and_ring() {
        let mut px = canvas();
        let c = N as f32 / 2.0;
        for a in 0..360 {
            let t = (a as f32).to_radians();
            red(&mut px, (c + 14.0 * t.cos()) as usize, (c + 14.0 * t.sin()) as usize);
        }
        for y in 30..34 {
            for x in 30..34 {
                red(&mut px, x, y);
            }
        }
        assert!(!is_marker(&px));
    }

    #[test]
    fn ignores_red_wall_and_plain_scene() {
        assert!(!is_marker(&canvas()));
        let mut px = canvas();
        for y in 0..N {
            for x in 0..N {
                red(&mut px, x, y);
            }
        }
        assert!(!is_marker(&px));
    }

    #[test]
    fn a_round_is_one_clip_and_needs_enough_kills() {
        use super::{Due, Rounds};
        let t0 = Instant::now();
        let s = |x: u64| t0 + Duration::from_secs(x);
        let mut r = Rounds::new(2, 10, 4);
        assert_eq!(r.kill(s(0), s(0)), None);
        assert_eq!(r.tick(s(30)), None); // round still on
        assert_eq!(r.kill(s(50), s(50)), None); // 50 s later, same round
        r.round_won(s(52));
        assert_eq!(r.tick(s(53)), None); // 4 s after the last kill aren't recorded yet
        // From 10 s before the first kill to 4 s after the last.
        assert_eq!(r.tick(s(55)), Some(Due::Save { seconds: 65, skip_end: 1, kills: 2 }));

        // One kill, then nothing: the round ends without a clip.
        assert_eq!(r.kill(s(200), s(200)), None);
        assert_eq!(r.tick(s(250)), None);
        assert_eq!(r.tick(s(291)), Some(Due::Skip { kills: 1 }));

        // Rounds are capped: a clip never spans more than one round's length.
        r.kill(s(400), s(400));
        r.kill(s(480), s(480));
        r.kill(s(560), s(560));
        assert_eq!(r.tick(s(600)), None);
        assert!(matches!(r.tick(s(611)), Some(Due::Save { kills: 3, .. })));
    }

    #[test]
    fn pack_round_trips() {
        assert_eq!(super::unpack(super::pack(245, 130)), (245, 130));
        assert_eq!(super::unpack(super::pack(30, 0)), (30, 0));
    }

    #[test]
    fn debounce_fires_on_short_flash_only() {
        let mut d = Debounce::default();
        assert!(d.feed(true).is_none());
        assert!(d.feed(true).is_none());
        assert!(d.feed(false).is_some()); // 2-frame flash
        assert!(d.feed(true).is_none());
        assert!(d.feed(false).is_none()); // 1 frame: noise
        for _ in 0..Debounce::MAX_FRAMES + 5 {
            d.feed(true);
        }
        assert!(d.feed(false).is_none()); // a reticle that stays: ignored
    }
}
