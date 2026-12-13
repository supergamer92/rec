//! Small areas of the screen being recorded, handed to the kill detectors.
//!
//! The detectors used to run an ffmpeg each, with a screen capture of its own, to
//! look at a patch of the game a few times a second. That cost more than the
//! recording (measured at 1440p: 10% and 6% of a CPU core for the two Siege ones,
//! against 5% for recording; 80 MB and ~100 threads apiece). The engine has every
//! frame already, so it copies the patches out itself: a tiny copy on the
//! graphics card, read back a moment later so nothing waits on it.

use super::capture::{Capture, Frame};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

/// An area of the monitor, in its pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

struct Reg {
    hmon: isize,
    area: Area,
    fps: u32,
    /// Shrink to this many pixels square and hand over RGB (else: the area, BGRA).
    shrink: Option<u32>,
    tx: SyncSender<Arc<Vec<u8>>>,
    /// The reader is gone, or was told to stop.
    closed: AtomicBool,
}

static TAPS: Mutex<Vec<Arc<Reg>>> = Mutex::new(Vec::new());
/// Goes up whenever TAPS (or a tap's `closed`) changes.
static CHANGED: AtomicU64 = AtomicU64::new(1);
/// The monitor the engine is recording (0: none), and when it last said so.
static LIVE: AtomicI64 = AtomicI64::new(0);
static LIVE_AT: AtomicU64 = AtomicU64::new(0);
/// How big its frames are: width, then height, in 32 bits each.
static LIVE_SIZE: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// Is the engine recording this monitor? (True through its restarts, too: it has
/// to have been quiet for a few seconds to count as gone.)
pub fn recording(hmon: isize) -> bool {
    LIVE.load(Ordering::Relaxed) == hmon as i64 && now_ms().saturating_sub(LIVE_AT.load(Ordering::Relaxed)) < 3000
}

/// The reading end: the frames, one after another, as bytes (`Read`), the way
/// ffmpeg's pipe delivered them. Ends (reads 0) when stopped or the engine is gone.
pub struct Tap {
    reg: Arc<Reg>,
    rx: Receiver<Arc<Vec<u8>>>,
    frame: Arc<Vec<u8>>,
    pos: usize,
}

/// For whoever started a tap: stop it, or see that it has ended.
#[derive(Clone)]
pub struct Handle(Arc<Reg>);

impl Handle {
    pub fn stop(&self) {
        self.0.closed.store(true, Ordering::Relaxed);
        CHANGED.fetch_add(1, Ordering::Relaxed);
    }

    pub fn ended(&self) -> bool {
        self.0.closed.load(Ordering::Relaxed)
    }
}

/// Starts handing out `area` of monitor `hmon`, `fps` times a second. None if the
/// engine isn't recording that monitor (the caller captures some other way).
pub fn open(hmon: isize, area: Area, fps: u32, shrink: Option<u32>) -> Option<(Tap, Handle)> {
    if !recording(hmon) || area.w == 0 || area.h == 0 || area.x < 0 || area.y < 0 {
        return None;
    }
    let (tx, rx) = sync_channel(4);
    let reg = Arc::new(Reg { hmon, area, fps: fps.max(1), shrink, tx, closed: AtomicBool::new(false) });
    TAPS.lock().unwrap().push(reg.clone());
    CHANGED.fetch_add(1, Ordering::Relaxed);
    Some((Tap { reg: reg.clone(), rx, frame: Arc::default(), pos: 0 }, Handle(reg)))
}

/// One picture of the whole screen being recorded, as it is when asked for (for
/// the pop-up's thumbnail). It's on its way from then; `take` collects it.
pub struct Snapshot {
    tap: Tap,
    size: (u32, u32),
}

/// None if the engine isn't recording.
pub fn snapshot() -> Option<Snapshot> {
    let size = LIVE_SIZE.load(Ordering::Relaxed);
    let size = ((size >> 32) as u32, size as u32);
    // Once a second: the first picture is the one wanted, and a whole screen
    // is too much to copy any more often than needed.
    let (tap, _) = open(LIVE.load(Ordering::Relaxed) as isize, Area { x: 0, y: 0, w: size.0, h: size.1 }, 1, None)?;
    Some(Snapshot { tap, size })
}

impl Snapshot {
    /// The picture (width, height, BGRA), if it has come or comes within `wait`.
    /// It doesn't while nothing on the screen changes: there's no new frame then.
    pub fn take(self, wait: Duration) -> Option<(u32, u32, Arc<Vec<u8>>)> {
        let frame = self.tap.rx.recv_timeout(wait).ok()?;
        (frame.len() == self.size.0 as usize * self.size.1 as usize * 4).then_some((self.size.0, self.size.1, frame))
    }
}

/// A small picture file (BMP, `to_w` pixels wide) of a `w`x`h` BGRA picture:
/// each new pixel is the average of the ones it covers.
pub fn small_bmp(bgra: &[u8], w: usize, h: usize, to_w: usize) -> Vec<u8> {
    let to_w = to_w.clamp(1, w.max(1));
    let to_h = (h * to_w / w.max(1)).max(1);
    // Rows are padded to four bytes, and stored bottom row first.
    let row = (to_w * 3).div_ceil(4) * 4;
    let mut out = Vec::with_capacity(54 + row * to_h);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&((54 + row * to_h) as u32).to_le_bytes());
    out.extend_from_slice(&[0, 0, 0, 0, 54, 0, 0, 0, 40, 0, 0, 0]);
    out.extend_from_slice(&(to_w as i32).to_le_bytes());
    out.extend_from_slice(&(to_h as i32).to_le_bytes());
    out.extend_from_slice(&[1, 0, 24, 0, 0, 0, 0, 0]);
    out.extend_from_slice(&((row * to_h) as u32).to_le_bytes());
    out.extend_from_slice(&[0x13, 0x0B, 0, 0, 0x13, 0x0B, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    for y in (0..to_h).rev() {
        let (y0, y1) = (y * h / to_h, ((y + 1) * h / to_h).max(y * h / to_h + 1));
        for x in 0..to_w {
            let (x0, x1) = (x * w / to_w, ((x + 1) * w / to_w).max(x * w / to_w + 1));
            let mut sum = [0u32; 3];
            for line in bgra[y0 * w * 4..y1 * w * 4].chunks_exact(w * 4) {
                for px in line[x0 * 4..x1 * 4].chunks_exact(4) {
                    sum[0] += px[0] as u32;
                    sum[1] += px[1] as u32;
                    sum[2] += px[2] as u32;
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            out.extend_from_slice(&[((sum[0] + n / 2) / n) as u8, ((sum[1] + n / 2) / n) as u8, ((sum[2] + n / 2) / n) as u8]);
        }
        out.resize(out.len() + row - to_w * 3, 0);
    }
    out
}

impl std::io::Read for Tap {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        while self.pos >= self.frame.len() {
            if self.reg.closed.load(Ordering::Relaxed) {
                return Ok(0);
            }
            match self.rx.recv_timeout(Duration::from_millis(500)) {
                Ok(f) => {
                    self.frame = f;
                    self.pos = 0;
                }
                // Nothing new is normal (a still screen). The engine being gone
                // isn't: end, and the detector starts over with what there is.
                Err(RecvTimeoutError::Timeout) if recording(self.reg.hmon) => {}
                Err(_) => return Ok(0),
            }
        }
        let n = out.len().min(self.frame.len() - self.pos);
        out[..n].copy_from_slice(&self.frame[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        self.reg.closed.store(true, Ordering::Relaxed);
        CHANGED.fetch_add(1, Ordering::Relaxed);
    }
}

struct Running {
    reg: Arc<Reg>,
    /// The patch on the graphics card, readable from the CPU (made on first use).
    staging: Option<ID3D11Texture2D>,
    /// A copy is on its way and hasn't been read back yet: how much of the area
    /// it holds (less than all of it if the area hangs off the screen).
    pending: Option<(u32, u32)>,
    /// When the next picture is due.
    next: Instant,
    /// The last one handed over. It goes again when a beat passes with nothing new
    /// on screen, so the reader gets a steady `fps` (as it did from ffmpeg's `fps`
    /// filter) and can count time in pictures.
    last: Option<Arc<Vec<u8>>>,
}

fn hand_over(reg: &Reg, data: Arc<Vec<u8>>) {
    // A reader that has fallen behind misses this one: it's watching a live screen,
    // and old pictures are no use to it.
    if let Err(TrySendError::Disconnected(_)) = reg.tx.try_send(data) {
        reg.closed.store(true, Ordering::Relaxed);
        CHANGED.fetch_add(1, Ordering::Relaxed);
    }
}

/// The engine's side: serves the taps for the monitor it records.
pub(super) struct Taps {
    hmon: isize,
    seen: u64,
    list: Vec<Running>,
}

impl Taps {
    pub fn new(hmon: isize) -> Self {
        Self { hmon, seen: 0, list: Vec::new() }
    }

    /// Call with every new frame from the screen (used for a picture or not), and
    /// regularly without one. Costs next to nothing while nobody is tapping.
    pub fn service(&mut self, capture: &Capture, frame: Option<&Frame>) {
        LIVE.store(self.hmon as i64, Ordering::Relaxed);
        LIVE_AT.store(now_ms(), Ordering::Relaxed);
        if let Some(f) = frame {
            LIVE_SIZE.store((f.width as u64) << 32 | f.height as u64, Ordering::Relaxed);
        }
        let changed = CHANGED.load(Ordering::Relaxed);
        if changed != self.seen {
            self.seen = changed;
            let mut all = TAPS.lock().unwrap();
            all.retain(|r| !r.closed.load(Ordering::Relaxed));
            self.list.retain(|t| !t.reg.closed.load(Ordering::Relaxed));
            for reg in all.iter().filter(|r| r.hmon == self.hmon) {
                if !self.list.iter().any(|t| Arc::ptr_eq(&t.reg, reg)) {
                    self.list.push(Running { reg: reg.clone(), staging: None, pending: None, next: Instant::now(), last: None });
                }
            }
        }
        let mut copied = false;
        for t in &mut self.list {
            let a = t.reg.area;
            // Read back the copy made last time, if the graphics card is done with it.
            if let (Some((cw, ch)), Some(staging)) = (t.pending, &t.staging) {
                match capture.read_back(staging, cw, ch, a.w, a.h) {
                    Ok(Some(bgra)) => {
                        t.pending = None;
                        let data = Arc::new(match t.reg.shrink {
                            Some(n) => shrink_to_rgb(&bgra, a.w as usize, a.h as usize, n as usize),
                            None => bgra,
                        });
                        hand_over(&t.reg, data.clone());
                        t.last = Some(data);
                    }
                    Ok(None) => {}
                    Err(_) => t.pending = None,
                }
            }
            let now = Instant::now();
            if t.pending.is_some() || now < t.next {
                continue;
            }
            let step = Duration::from_secs_f64(1.0 / t.reg.fps as f64);
            let Some(f) = frame else {
                // A whole beat with nothing new on screen: the same picture again.
                if let Some(last) = t.last.as_ref().filter(|_| now >= t.next + step) {
                    hand_over(&t.reg, last.clone());
                    t.next = if now > t.next + step * 3 { now } else { t.next + step };
                }
                continue;
            };
            // The part of the area that's on the screen.
            let (cw, ch) = (a.w.min(f.width.saturating_sub(a.x as u32)), a.h.min(f.height.saturating_sub(a.y as u32)));
            if cw == 0 || ch == 0 {
                continue;
            }
            if t.staging.is_none() {
                t.staging = capture.staging(a.w, a.h).ok();
            }
            let Some(staging) = &t.staging else { continue };
            capture.copy_area(f, staging, a.x as u32, a.y as u32, cw, ch);
            copied = true;
            t.pending = Some((cw, ch));
            // On a steady beat, not "this long after the last one" (which would
            // run slow by however late each frame happened to come).
            t.next = if now > t.next + step * 2 { now + step } else { t.next + step };
        }
        if copied {
            // Send the copies off now, so they're done by the time they're asked for.
            capture.flush();
        }
    }
}

/// Shrinks a `w`x`h` BGRA picture to `n`x`n` RGB by averaging the pixels each new
/// one covers (partly covered ones count for the part covered): what ffmpeg's
/// `scale=n:n:flags=area,format=rgb24` did for the detector.
pub fn shrink_to_rgb(bgra: &[u8], w: usize, h: usize, n: usize) -> Vec<u8> {
    // For each new pixel along one side: the old ones it covers, with their share.
    let spans = |len: usize| -> Vec<Vec<(usize, f32)>> {
        let step = len as f32 / n as f32;
        (0..n)
            .map(|o| {
                let (a, b) = (o as f32 * step, (o + 1) as f32 * step);
                (a.floor() as usize..(b.ceil() as usize).min(len))
                    .filter_map(|i| {
                        let part = b.min(i as f32 + 1.0) - a.max(i as f32);
                        (part > 0.0).then_some((i, part / step))
                    })
                    .collect()
            })
            .collect()
    };
    let (xs, ys) = (spans(w), spans(h));
    // Across first (into rows of n RGB values), then down.
    let mut rows = vec![0f32; h * n * 3];
    for y in 0..h {
        let line = &bgra[y * w * 4..(y + 1) * w * 4];
        for (x, span) in xs.iter().enumerate() {
            let (mut r, mut g, mut b) = (0f32, 0f32, 0f32);
            for &(i, k) in span {
                b += line[i * 4] as f32 * k;
                g += line[i * 4 + 1] as f32 * k;
                r += line[i * 4 + 2] as f32 * k;
            }
            rows[(y * n + x) * 3..(y * n + x) * 3 + 3].copy_from_slice(&[r, g, b]);
        }
    }
    let mut out = vec![0u8; n * n * 3];
    for (y, span) in ys.iter().enumerate() {
        for x in 0..n {
            let mut rgb = [0f32; 3];
            for &(i, k) in span {
                for c in 0..3 {
                    rgb[c] += rows[(i * n + x) * 3 + c] * k;
                }
            }
            for c in 0..3 {
                out[(y * n + x) * 3 + c] = (rgb[c] + 0.5).clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}
