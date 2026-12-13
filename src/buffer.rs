//! The rolling "replay buffer": the recorder writes numbered .ts chunks into a temp
//! folder, we delete old ones, and saving a clip is a lossless join of the newest
//! chunks (by `engine::join` for the built-in engine's chunks, else by ffmpeg).
//!
//! Record mode (start/stop, like OBS) uses the same chunks: while a recording runs,
//! nothing from its first chunk on is deleted, and stopping joins them all. So
//! recording costs no extra capture or encoding, only disk space.

use anyhow::{Context, Result, bail};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

pub struct Buffer {
    pub dir: PathBuf,
    segment_seconds: u32,
    keep: usize,
    /// Held while cleaning up or while picking segments for a clip, so cleanup can
    /// never delete a chunk a save is about to use.
    lock: Mutex<()>,
    /// Chunks from this index on are kept past the usual length (a Siege round with
    /// kills in it, until its clip is saved).
    pin: Mutex<Option<u64>>,
    /// The recording in progress (record mode), mirrored in `recording.json` next to
    /// the buffer so a crash or reload doesn't lose it.
    rec: Mutex<Option<Recording>>,
    /// The built-in engine's controls, while it records: to end the chunk being
    /// written early (see `wait_past`), and to keep it going through a still
    /// screen while a recording runs.
    engine: Mutex<Option<std::sync::Arc<crate::engine::Control>>>,
    /// The built-in engine has written chunks here: they're joined without ffmpeg.
    native: std::sync::atomic::AtomicBool,
}

/// The picture of a clip that the pop-up shows.
#[derive(Clone, Copy, PartialEq)]
enum Thumb {
    None,
    /// The clip runs up to now: the screen as it is (from the engine, if it's
    /// the one recording; that's there at once).
    Now,
    /// The clip ended a while ago: where its last chunk starts.
    Past,
}

/// Chunks picked for a clip: the staging folder they're linked into, the links
/// (with their numbers), and when the last one ended.
type Picked = (PathBuf, Vec<(u64, PathBuf)>, Option<std::time::SystemTime>);

/// A recording in progress.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Recording {
    /// Its first chunk.
    pub start: u64,
    /// Chunks where it had to restart at a new resolution. Chunks of different sizes
    /// can't be joined, so each break starts a new file ("part 2"...).
    pub breaks: Vec<u64>,
    /// When it started (Unix seconds), for its name and the elapsed time.
    pub started: u64,
    /// The app it's named after and filed under, and its exe (for the icon).
    pub app: String,
    pub exe: Option<String>,
}

impl Recording {
    pub fn elapsed(&self) -> Duration {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
        Duration::from_secs(now.saturating_sub(self.started))
    }

    /// Chunk ranges (first, last) of each file to write, given the last chunk.
    pub fn parts(&self, last: u64) -> Vec<(u64, u64)> {
        let mut cuts: Vec<u64> = self.breaks.iter().copied().filter(|b| *b > self.start && *b <= last).collect();
        cuts.sort_unstable();
        cuts.dedup();
        let mut from = self.start;
        let mut out = Vec::new();
        for c in cuts {
            out.push((from, c - 1));
            from = c;
        }
        if from <= last {
            out.push((from, last));
        }
        out
    }
}

/// Where a buffer folder keeps its recording state (inside it, so it moves and goes
/// with the chunks).
fn rec_file(dir: &Path) -> PathBuf {
    dir.join("recording.json")
}

fn load_rec(dir: &Path) -> Option<Recording> {
    serde_json::from_slice(&std::fs::read(rec_file(dir)).ok()?).ok()
}

/// The recording in progress in the running Rec, if any (for the clips window).
pub fn current_recording() -> Option<Recording> {
    load_rec(&std::env::temp_dir().join("rec").join("buffer"))
}

/// A recording left behind (Rec crashed or quit mid-recording, or new settings
/// changed the recording format): moves its chunks out of the way, so a fresh buffer
/// can start right away, and returns the folder they're in now. Save it with
/// `save_recording` on a `Buffer::new(that folder, .., true)`.
pub fn take_recording(dir: &Path) -> Option<PathBuf> {
    let rec = load_rec(dir)?;
    let aside = dir.with_file_name(format!("recording-{}", rec.started));
    let _ = std::fs::remove_dir_all(&aside);
    std::fs::rename(dir, &aside).ok()?;
    Some(aside)
}

/// However long a round goes, never keep more than this pinned.
const MAX_PINNED_SECONDS: u32 = 330;

impl Buffer {
    /// `keep_existing`: reuse chunks from the previous session (settings reload that
    /// didn't change the recording format), so reloading doesn't lose your buffer.
    pub fn new(dir: PathBuf, segment_seconds: u32, clip_seconds: u32, keep_existing: bool) -> Result<Self> {
        if !keep_existing {
            let _ = std::fs::remove_dir_all(&dir);
        }
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let keep = clip_seconds.div_ceil(segment_seconds) as usize + 3;
        let rec = if keep_existing { load_rec(&dir) } else { None };
        if rec.is_none() {
            let _ = std::fs::remove_file(rec_file(&dir));
        }
        Ok(Self { dir, segment_seconds, keep, lock: Mutex::new(()), pin: Mutex::new(None), rec: Mutex::new(rec), engine: Mutex::new(None), native: false.into() })
    }

    /// The built-in engine's controls, while it's the one recording.
    pub fn set_engine(&self, control: Option<std::sync::Arc<crate::engine::Control>>) {
        let recording = self.rec.lock().unwrap().is_some();
        if let Some(c) = &control {
            c.keep_awake.store(recording, Relaxed);
            self.native.store(true, Relaxed);
        }
        *self.engine.lock().unwrap() = control;
    }

    /// ffmpeg records from here on: its chunks are for ffmpeg to join (and it's
    /// started early for that, see `save_with`).
    pub fn recorded_by_ffmpeg(&self) {
        self.native.store(false, Relaxed);
    }

    /// A recording has to be continuous: the engine mustn't pause for a still screen.
    fn keep_awake(&self, on: bool) {
        if let Some(c) = self.engine.lock().unwrap().as_ref() {
            c.keep_awake.store(on, Relaxed);
        }
    }

    /// All chunks currently on disk, oldest first.
    pub fn segments(&self) -> Vec<(u64, PathBuf)> {
        let mut v: Vec<(u64, PathBuf)> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                let idx = name.strip_prefix("seg_")?.strip_suffix(".ts")?.parse().ok()?;
                Some((idx, e.path()))
            })
            .collect();
        v.sort_unstable_by_key(|(i, _)| *i);
        v
    }

    pub fn next_index(&self) -> u64 {
        self.segments().last().map_or(0, |(i, _)| i + 1)
    }

    /// Drop all chunks older than `index` (used when a capture restart changed the
    /// resolution, since chunks of different sizes can't be joined into one clip).
    /// A recording keeps its chunks: it carries on in a new file from here instead.
    pub fn drop_before(&self, index: u64) {
        let _g = self.lock.lock().unwrap();
        let mut keep_from = index;
        if let Some(r) = self.rec.lock().unwrap().as_mut() {
            r.breaks.push(index);
            self.write_rec(Some(r));
            keep_from = keep_from.min(r.start);
        }
        for (_, p) in self.segments().into_iter().filter(|(i, _)| *i < keep_from) {
            let _ = std::fs::remove_file(p);
        }
    }

    pub fn path_of(&self, index: u64) -> PathBuf {
        self.dir.join(format!("seg_{index:08}.ts"))
    }

    /// Keep everything from `seconds` ago until `unpin` (or `MAX_PINNED_SECONDS`).
    pub fn pin_back(&self, seconds: u32) {
        let idx = self.next_index().saturating_sub(seconds.div_ceil(self.segment_seconds) as u64 + 1);
        let mut pin = self.pin.lock().unwrap();
        *pin = Some(pin.map_or(idx, |p| p.min(idx)));
    }

    pub fn unpin(&self) {
        *self.pin.lock().unwrap() = None;
    }

    pub fn cleanup(&self) {
        let _g = self.lock.lock().unwrap();
        let segs = self.segments();
        let max = (MAX_PINNED_SECONDS.div_ceil(self.segment_seconds) as usize).max(self.keep);
        let pin = *self.pin.lock().unwrap();
        let recording = self.rec.lock().unwrap().as_ref().map(|r| r.start);
        let excess = segs.len().saturating_sub(self.keep);
        for (i, (idx, p)) in segs.iter().enumerate().take(excess) {
            let pinned = pin.is_some_and(|pin| *idx >= pin) && segs.len() - i <= max;
            if !pinned && !recording.is_some_and(|r| *idx >= r) {
                let _ = std::fs::remove_file(p);
            }
        }
    }

    fn write_rec(&self, rec: Option<&Recording>) {
        let f = rec_file(&self.dir);
        match rec.and_then(|r| serde_json::to_vec(r).ok()) {
            Some(b) => {
                let _ = std::fs::write(&f, b);
            }
            None => {
                let _ = std::fs::remove_file(&f);
            }
        }
    }

    /// The recording in progress, if any.
    pub fn recording(&self) -> Option<Recording> {
        self.rec.lock().unwrap().clone()
    }

    /// Starts a recording at the chunk being written now (so it begins at most one
    /// chunk before you pressed the key, never after).
    pub fn start_recording(&self, app: String, exe: Option<String>) -> Recording {
        let _g = self.lock.lock().unwrap();
        // The chunk being written, unless the buffer was paused (no game) and the
        // newest chunk is old: then the next one.
        let fresh = Duration::from_secs(self.segment_seconds as u64 * 2 + 2);
        let start = match self.segments().last() {
            Some((i, p)) if std::fs::metadata(p).and_then(|m| m.modified()).is_ok_and(|m| m.elapsed().is_ok_and(|e| e < fresh)) => *i,
            Some((i, _)) => i + 1,
            None => 0,
        };
        let started = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
        let r = Recording { start, breaks: Vec::new(), started, app, exe };
        self.write_rec(Some(&r));
        *self.rec.lock().unwrap() = Some(r.clone());
        self.keep_awake(true);
        r
    }

    /// Ends the recording in progress and saves it: `out` for the first part, `out
    /// part 2.mp4`... for any after a resolution change. Waits for the chunk being
    /// written now, so the recording runs right up to the key press. Returns the
    /// files written and when the last one ended (wall clock).
    pub fn stop_recording(&self, ffmpeg: &Path, out: &Path) -> Result<Vec<(PathBuf, Option<std::time::SystemTime>)>> {
        let Some(rec) = self.recording() else { bail!("not recording") };
        let current = self.segments().last().map_or(rec.start, |(i, _)| *i);
        self.wait_past(current, 0);
        let result = self.save_recording(ffmpeg, &rec, current, out);
        *self.rec.lock().unwrap() = None;
        self.write_rec(None);
        self.keep_awake(false);
        result
    }

    /// Saves `rec`'s chunks up to `last` (see `stop_recording`).
    pub fn save_recording(&self, ffmpeg: &Path, rec: &Recording, last: u64, out: &Path) -> Result<Vec<(PathBuf, Option<std::time::SystemTime>)>> {
        let mut files = Vec::new();
        for (n, (from, to)) in rec.parts(last).into_iter().enumerate() {
            let file = if n == 0 {
                out.to_path_buf()
            } else {
                let stem = out.file_stem().unwrap_or_default().to_string_lossy();
                out.with_file_name(format!("{stem} part {}.mp4", n + 1))
            };
            // Not +faststart: it would write a long recording a second time. Players
            // (and the clips window) seek to the index at the end just fine.
            match self.save_with(ffmpeg, &file, false, Thumb::None, |b| b.link(from, to)) {
                Ok((_, end)) => files.push((file, end)),
                Err(e) if files.is_empty() && n + 1 == rec.parts(last).len() => return Err(e),
                Err(e) => crate::log!("recording part {} not saved: {e:#}", n + 1),
            }
        }
        if files.is_empty() {
            bail!("the recording had nothing in it");
        }
        Ok(files)
    }

    /// Waits (up to two chunks) until chunk `current` is finished, i.e. a newer one
    /// has started. `skip_end` seconds or more means the clip ends in the past and
    /// doesn't need it.
    ///
    /// The built-in engine is told to end the chunk right now instead of when it's
    /// full, so this takes a moment rather than up to a chunk's length. Returns
    /// whether the chunk was ended early: it's then shorter than the others.
    fn wait_past(&self, current: u64, skip_end: u32) -> bool {
        if skip_end >= self.segment_seconds {
            return false;
        }
        let engine = self.engine.lock().unwrap().clone();
        // Paused (a still screen): the newest chunk is finished, wherever it had got
        // to, and nothing comes after it to wait for.
        let idle = || engine.as_ref().is_some_and(|c| c.idle.load(Relaxed));
        if idle() {
            return true;
        }
        if let Some(c) = &engine {
            c.cut.store(true, Relaxed);
        }
        let deadline = Instant::now() + Duration::from_secs(self.segment_seconds as u64 * 2 + 2);
        while Instant::now() < deadline && !idle() && self.segments().last().is_some_and(|(i, _)| *i <= current) {
            std::thread::sleep(Duration::from_millis(if engine.is_some() { 5 } else { 50 }));
        }
        engine.is_some()
    }

    /// Save the last `clip_seconds` to `out`, minus the newest `skip_end` seconds (a
    /// round clip ends at the last kill, not when it's saved). Waits for the chunk being
    /// written when the hotkey was pressed to finish, so the clip includes the moment.
    /// Returns a small BMP of the clipped moment for the pop-up, if one was made, and
    /// when (wall clock) the clip's last moment was recorded.
    pub fn save_clip(&self, ffmpeg: &Path, clip_seconds: u32, skip_end: u32, out: &Path) -> Result<(Option<PathBuf>, Option<std::time::SystemTime>)> {
        let Some((current, _)) = self.segments().last().cloned() else {
            bail!("buffer is empty (recording not running yet?)");
        };
        let thumb = if skip_end < self.segment_seconds { Thumb::Now } else { Thumb::Past };
        self.save_with(ffmpeg, out, true, thumb, |b| b.collect(current, clip_seconds, skip_end))
    }

    /// Joins the chunks `pick` hard-links into a staging folder into `out`. With
    /// `thumb`, also grabs a small BMP of the last moment for the pop-up.
    fn save_with(
        &self,
        ffmpeg: &Path,
        out: &Path,
        faststart: bool,
        thumb: Thumb,
        pick: impl FnOnce(&Self) -> Result<Picked>,
    ) -> Result<(Option<PathBuf>, Option<std::time::SystemTime>)> {
        if let Some(dir) = out.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // The engine's chunks we join ourselves. For ffmpeg's, start ffmpeg right
        // away (it takes ~1s to launch) and hand it the file list on stdin once the
        // chunks are ready, so its startup overlaps the wait below.
        let native = self.native.load(Relaxed);
        let mut child = if native { None } else { Some(concat(ffmpeg, out, faststart)?) };
        // The pop-up's picture, in parallel: the engine's own of the screen right
        // now, or else ffmpeg's of where the clip's last chunk starts.
        let thumb_file = self.dir.with_file_name("toast.bmp");
        if thumb != Thumb::None {
            let _ = std::fs::remove_file(&thumb_file);
        }
        let snapshot = if thumb == Thumb::Now { crate::engine::tap::snapshot() } else { None };
        let mut thumb_child = if thumb != Thumb::None && snapshot.is_none() { thumbnail(ffmpeg, &thumb_file) } else { None };
        let result = pick(self).and_then(|(staging, chunks, end)| {
            if let Some(tc) = thumb_child.as_mut() {
                if let (Some(mut stdin), Some((_, last))) = (tc.stdin.take(), chunks.last()) {
                    let _ = writeln!(stdin, "{}", list_line(last));
                }
            }
            let joined: Result<()> = (|| {
                if native {
                    let files: Vec<PathBuf> = chunks.iter().map(|(_, p)| p.clone()).collect();
                    match crate::engine::join::join(&files, out, faststart) {
                        Ok(()) => return Ok(()),
                        Err(e) => crate::log!("joining with ffmpeg instead: {e:#}"),
                    }
                }
                let mut child = match child.take() {
                    Some(c) => c,
                    None => concat(ffmpeg, out, faststart)?,
                };
                let mut stdin = child.stdin.take().context("ffmpeg stdin")?;
                stdin.write_all(self.concat_list(&chunks).as_bytes())?;
                drop(stdin); // EOF: ffmpeg starts joining
                let output = child.wait_with_output()?;
                if !output.status.success() {
                    bail!("ffmpeg concat failed: {}", String::from_utf8_lossy(&output.stderr).trim());
                }
                Ok(())
            })();
            if let Some(snapshot) = snapshot.filter(|_| joined.is_ok()) {
                // Long since there, unless nothing on screen is changing.
                match snapshot.take(Duration::from_millis(100)) {
                    Some((w, h, bgra)) => {
                        let _ = std::fs::write(&thumb_file, crate::engine::tap::small_bmp(&bgra, w as usize, h as usize, 320));
                    }
                    None => thumb_child = thumbnail(ffmpeg, &thumb_file),
                }
                if let (Some(tc), Some((_, last))) = (thumb_child.as_mut(), chunks.last()) {
                    if let Some(mut stdin) = tc.stdin.take() {
                        let _ = writeln!(stdin, "{}", list_line(last));
                    }
                }
            }
            if let Some(mut tc) = thumb_child.take() {
                let _ = tc.wait();
            }
            let _ = std::fs::remove_dir_all(&staging);
            joined?;
            Ok((thumb_file.exists().then_some(thumb_file.clone()), end))
        });
        for mut c in [child, thumb_child].into_iter().flatten() {
            let _ = c.kill();
            let _ = c.wait();
        }
        if result.is_err() {
            let _ = std::fs::remove_file(out);
        }
        result
    }

    /// Waits for chunk `current` to finish, then hard-links the newest chunks into a
    /// staging folder and returns it, the links, and when the last chunk ended (its
    /// last write: the encoder writes each frame within a few ms).
    fn collect(&self, current: u64, clip_seconds: u32, skip_end: u32) -> Result<Picked> {
        let cut = self.wait_past(current, skip_end);
        // Whole chunks only: round the skipped tail down, so the end is never cut short.
        let skip = (skip_end / self.segment_seconds) as u64;
        let last = current.saturating_sub(skip);
        // A chunk that was cut short doesn't count towards the length asked for.
        let count = clip_seconds.saturating_sub(skip_end).div_ceil(self.segment_seconds).max(1) as u64 + cut as u64;
        let first = {
            let _g = self.lock.lock().unwrap();
            let segs: Vec<u64> = self.segments().into_iter().map(|(i, _)| i).filter(|i| *i <= last).collect();
            segs[segs.len().saturating_sub(count as usize)..].first().copied().unwrap_or(last)
        };
        self.link(first, last)
    }

    /// Hard-links chunks `first..=last` into a staging folder (instant, no copying),
    /// so the buffer lock is held only for a moment and the join can take its time.
    fn link(&self, first: u64, last: u64) -> Result<Picked> {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let staging = self.dir.with_file_name(format!("staging_{}_{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&staging);
        std::fs::create_dir_all(&staging)?;
        let mut end = None;
        let mut linked: Vec<(u64, PathBuf)> = Vec::new();
        {
            let _g = self.lock.lock().unwrap();
            for (i, src) in self.segments().into_iter().filter(|(i, _)| (first..=last).contains(i)) {
                end = std::fs::metadata(&src).and_then(|m| m.modified()).ok();
                let dst = staging.join(src.file_name().unwrap());
                if std::fs::hard_link(&src, &dst).is_err() {
                    std::fs::copy(&src, &dst)?;
                }
                linked.push((i, dst));
            }
        }
        if linked.is_empty() {
            let _ = std::fs::remove_dir_all(&staging);
            bail!("no completed segments to save");
        }
        Ok((staging, linked, end))
    }

    /// The list of chunks ffmpeg joins from.
    fn concat_list(&self, linked: &[(u64, PathBuf)]) -> String {
        // Where each chunk's pictures start. Where the next chunk carries straight
        // on, the list says exactly how long this one is: left to itself the join
        // takes a chunk to last until its last sound frame ends, a few ms past its
        // last picture, and puts a small hitch (in picture and sound) at every
        // chunk boundary.
        let starts: Vec<Option<u64>> = linked.iter().map(|(_, p)| first_video_pts(p)).collect();
        let longest = 90_000 * (self.segment_seconds as u64 * 2 + 1);
        let mut list = String::new();
        for (n, (i, dst)) in linked.iter().enumerate() {
            list.push_str(&list_line(dst));
            list.push('\n');
            if let (Some(a), Some((next, _)), Some(Some(b))) = (starts[n], linked.get(n + 1), starts.get(n + 1)) {
                let ticks = b.wrapping_sub(a) & 0x1_FFFF_FFFF;
                if *next == i + 1 && ticks > 0 && ticks <= longest {
                    list.push_str(&format!("duration {:.6}\n", ticks as f64 / 90_000.0));
                }
            }
        }
        list
    }
}

/// A chunk, as a line of ffmpeg's list of files to join.
fn list_line(file: &Path) -> String {
    format!("file '{}'", file.to_string_lossy().replace('\\', "/").replace('\'', "'\\''"))
}

/// Starts an ffmpeg that makes the pop-up's small picture, from the first picture
/// of the chunk listed on its stdin.
fn thumbnail(ffmpeg: &Path, to: &Path) -> Option<std::process::Child> {
    crate::recorder::ffmpeg_cmd(ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "concat", "-safe", "0"])
        .args(["-protocol_whitelist", "file,pipe", "-i", "pipe:0", "-frames:v", "1"])
        .args(["-vf", "scale=320:-2", "-pix_fmt", "bgr24", "-c:v", "bmp"])
        .arg(to)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

/// Starts an ffmpeg that joins the chunks listed on its stdin into `out`.
fn concat(ffmpeg: &Path, out: &Path, faststart: bool) -> Result<std::process::Child> {
    let mut cmd = crate::recorder::ffmpeg_cmd(ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-f", "concat", "-safe", "0"])
        .args(["-protocol_whitelist", "file,pipe", "-i", "pipe:0"])
        .args(["-map", "0", "-c", "copy", "-avoid_negative_ts", "make_zero"]);
    if faststart {
        cmd.args(["-movflags", "+faststart"]);
    }
    cmd.arg(out).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().context("running ffmpeg concat")
}

/// The timestamp (90 kHz ticks) of a chunk's first picture, read from the start of
/// the MPEG-TS file: the first packet that begins a video PES packet.
pub fn first_video_pts(file: &Path) -> Option<u64> {
    use std::io::Read;
    let mut buf = vec![0u8; 188 * 512];
    let n = std::fs::File::open(file).ok()?.read(&mut buf).ok()?;
    for p in buf[..n].chunks_exact(188) {
        // Sync byte, and "a new packet starts here".
        if p[0] != 0x47 || p[1] & 0x40 == 0 {
            continue;
        }
        let body = match p[3] & 0x30 {
            0x10 => 4,
            0x30 => 5 + p[4] as usize,
            _ => continue,
        };
        let Some(pes) = p.get(body..body + 14) else { continue };
        // PES start code, a video stream, and a PTS present.
        if pes[..3] != [0, 0, 1] || pes[3] & 0xF0 != 0xE0 || pes[7] & 0x80 == 0 {
            continue;
        }
        let t = &pes[9..14];
        return Some((t[0] as u64 & 0x0E) << 29 | (t[1] as u64) << 22 | (t[2] as u64 & 0xFE) << 14 | (t[3] as u64) << 7 | (t[4] as u64) >> 1);
    }
    None
}

/// Video resolution of a chunk, read from ffmpeg's stream info (~50ms).
pub fn video_size(ffmpeg: &Path, file: &Path) -> Option<(u32, u32)> {
    let out = crate::recorder::ffmpeg_cmd(ffmpeg).arg("-hide_banner").arg("-i").arg(file).output().ok()?;
    let text = String::from_utf8_lossy(&out.stderr);
    let line = text.lines().find(|l| l.contains("Video:"))?;
    line.split([',', ' ']).find_map(|tok| {
        let (w, h) = tok.split_once('x')?;
        Some((w.parse().ok()?, h.parse().ok()?))
    })
}

#[cfg(test)]
mod tests {
    use super::Buffer;

    fn dir(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("rec-test-{name}-{}", std::process::id()))
    }

    fn make(b: &Buffer, range: std::ops::Range<u64>) {
        for i in range {
            std::fs::write(b.path_of(i), b"x").unwrap();
        }
    }

    fn indices(b: &Buffer) -> Vec<u64> {
        b.segments().into_iter().map(|s| s.0).collect()
    }

    #[test]
    fn pinned_round_outlives_the_usual_buffer_then_goes() {
        let d = dir("pin");
        let b = Buffer::new(d.clone(), 2, 10, false).unwrap(); // keeps 8 chunks
        make(&b, 0..10);
        b.pin_back(10); // a kill: keep from ~10 s ago (chunk 4) on
        make(&b, 10..30);
        b.cleanup();
        assert_eq!(indices(&b), (4..30).collect::<Vec<_>>());
        b.unpin();
        b.cleanup();
        assert_eq!(indices(&b), (22..30).collect::<Vec<_>>());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn clip_ending_in_the_past_leaves_off_the_newest_chunks() {
        let d = dir("skip");
        let b = Buffer::new(d.clone(), 2, 60, false).unwrap();
        make(&b, 0..30);
        let (staging, chunks, end) = b.collect(29, 20, 5).unwrap();
        assert_eq!(chunks.iter().map(|c| c.0).collect::<Vec<_>>(), (20..28).collect::<Vec<_>>());
        let list = b.concat_list(&chunks);
        let got: Vec<&str> = list.lines().map(|l| &l[l.len() - 13..l.len() - 4]).collect();
        let want: Vec<String> = (20..28).map(|i| format!("_{i:08}")).collect();
        assert_eq!(got, want.iter().map(|s| &s[..]).collect::<Vec<_>>());
        // The clip ends when its last chunk (27) was last written.
        assert_eq!(end, std::fs::metadata(b.path_of(27)).and_then(|m| m.modified()).ok());
        let _ = std::fs::remove_dir_all(&staging);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_recording_keeps_its_chunks_and_survives_a_reload() {
        let d = dir("rec");
        let b = Buffer::new(d.clone(), 2, 10, false).unwrap(); // keeps 8 chunks
        make(&b, 0..10);
        let rec = b.start_recording("Game".into(), None);
        assert_eq!(rec.start, 9, "starts at the chunk being written");
        make(&b, 10..40);
        b.cleanup();
        assert_eq!(indices(&b), (9..40).collect::<Vec<_>>());
        // A resolution change mid-recording: the recording keeps going in a new part.
        b.drop_before(30);
        assert_eq!(indices(&b), (9..40).collect::<Vec<_>>());
        assert_eq!(b.recording().unwrap().parts(39), vec![(9, 29), (30, 39)]);
        // A settings reload that keeps the buffer keeps the recording too...
        drop(b);
        let b = Buffer::new(d.clone(), 2, 10, true).unwrap();
        assert_eq!(b.recording().unwrap().breaks, vec![30]);
        drop(b);
        // ...and one that doesn't moves it aside to be saved.
        let aside = super::take_recording(&d).unwrap();
        assert!(!d.exists());
        let b = Buffer::new(aside.clone(), 2, 10, true).unwrap();
        assert_eq!(b.recording().unwrap().start, 9);
        assert_eq!(indices(&b).len(), 31);
        let _ = std::fs::remove_dir_all(&aside);
    }

    #[test]
    fn a_stale_buffer_does_not_start_a_recording_in_the_past() {
        let d = dir("stale");
        let b = Buffer::new(d.clone(), 2, 10, false).unwrap();
        make(&b, 0..3);
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
        std::fs::File::options().write(true).open(b.path_of(2)).unwrap().set_modified(old).unwrap();
        assert_eq!(b.start_recording("Desktop".into(), None).start, 3);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_recording_is_joined_into_one_file_per_part() {
        let Ok(ffmpeg) = crate::recorder::find_ffmpeg(&crate::config::Config::default()) else { return };
        let d = dir("join");
        let b = Buffer::new(d.clone(), 1, 10, false).unwrap();
        let ok = crate::recorder::ffmpeg_cmd(&ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc=size=160x120:rate=10"])
            .args(["-f", "lavfi", "-i", "sine=f=440", "-t", "6", "-c:v", "libx264", "-g", "10", "-c:a", "aac"])
            .args(["-f", "segment", "-segment_time", "1", "-segment_format", "mpegts"])
            .arg(d.join("seg_%08d.ts"))
            .status()
            .unwrap();
        assert!(ok.success());
        assert_eq!(indices(&b), (0..6).collect::<Vec<_>>());
        let rec = super::Recording { start: 1, breaks: vec![4], started: 0, app: "Game".into(), exe: None };
        // These are ffmpeg's chunks, for ffmpeg to join: also once the built-in
        // engine has recorded here (our own join turns down chunks that aren't
        // the engine's, and ffmpeg takes over).
        for engine in [false, true] {
            if engine {
                b.set_engine(Some(Default::default()));
            }
            let out = d.with_file_name(format!("rec-test-out-{}.mp4", std::process::id()));
            let files = b.save_recording(&ffmpeg, &rec, 5, &out).unwrap();
            assert_eq!(files.len(), 2);
            let len = |p: &std::path::Path| crate::clips::mp4_info(p).unwrap().0;
            assert!((len(&files[0].0) - 3.0).abs() < 0.7, "part 1: {}", len(&files[0].0));
            assert!((len(&files[1].0) - 2.0).abs() < 0.7, "part 2: {}", len(&files[1].0));
            assert!(files[1].0.to_string_lossy().ends_with(" part 2.mp4"));
            for (f, _) in files {
                let _ = std::fs::remove_file(f);
            }
        }
        let _ = std::fs::remove_dir_all(&d);
    }
}
