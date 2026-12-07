//! The rolling "replay buffer": ffmpeg writes numbered .ts chunks into a temp folder,
//! we delete old ones, and saving a clip is a lossless concat of the newest chunks.

use anyhow::{Context, Result, bail};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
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
        Ok(Self { dir, segment_seconds, keep, lock: Mutex::new(()), pin: Mutex::new(None) })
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
    pub fn drop_before(&self, index: u64) {
        let _g = self.lock.lock().unwrap();
        for (_, p) in self.segments().into_iter().filter(|(i, _)| *i < index) {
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
        let excess = segs.len().saturating_sub(self.keep);
        for (i, (idx, p)) in segs.iter().enumerate().take(excess) {
            let pinned = pin.is_some_and(|pin| *idx >= pin) && segs.len() - i <= max;
            if !pinned {
                let _ = std::fs::remove_file(p);
            }
        }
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
        if let Some(dir) = out.parent() {
            std::fs::create_dir_all(dir)?;
        }

        // Start ffmpeg right away (it takes ~1s to launch) and hand it the file list
        // on stdin once the chunks are ready, so its startup overlaps the wait below.
        let mut child = crate::recorder::ffmpeg_cmd(ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "concat", "-safe", "0"])
            .args(["-protocol_whitelist", "file,pipe", "-i", "pipe:0"])
            .args(["-map", "0", "-c", "copy", "-avoid_negative_ts", "make_zero", "-movflags", "+faststart"])
            .arg(out)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("running ffmpeg concat")?;
        // In parallel: a thumbnail of the newest chunk (the moment you pressed the key).
        let thumb = self.dir.with_file_name("toast.bmp");
        let _ = std::fs::remove_file(&thumb);
        let mut thumb_child = crate::recorder::ffmpeg_cmd(ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "concat", "-safe", "0"])
            .args(["-protocol_whitelist", "file,pipe", "-i", "pipe:0", "-frames:v", "1"])
            .args(["-vf", "scale=320:-2", "-pix_fmt", "bgr24", "-c:v", "bmp"])
            .arg(&thumb)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok();
        let result = self.collect(current, clip_seconds, skip_end).and_then(|(staging, list, end)| {
            if let Some(tc) = thumb_child.as_mut() {
                if let (Some(mut stdin), Some(last)) = (tc.stdin.take(), list.lines().last()) {
                    let _ = writeln!(stdin, "{last}");
                }
            }
            let mut stdin = child.stdin.take().context("ffmpeg stdin")?;
            stdin.write_all(list.as_bytes())?;
            drop(stdin); // EOF: ffmpeg starts joining
            let output = child.wait_with_output()?;
            if let Some(mut tc) = thumb_child.take() {
                let _ = tc.wait();
            }
            let _ = std::fs::remove_dir_all(&staging);
            if !output.status.success() {
                bail!("ffmpeg concat failed: {}", String::from_utf8_lossy(&output.stderr).trim());
            }
            Ok((thumb.exists().then_some(thumb), end))
        });
        if let Some(mut tc) = thumb_child {
            let _ = tc.kill();
        }
        if result.is_err() {
            let _ = std::fs::remove_file(out);
        }
        result
    }

    /// Waits for chunk `current` to finish, then hard-links the newest chunks into a
    /// staging folder and returns it, the concat list, and when the last chunk ended
    /// (its last write: the encoder writes each frame within a few ms).
    fn collect(&self, current: u64, clip_seconds: u32, skip_end: u32) -> Result<(PathBuf, String, Option<std::time::SystemTime>)> {
        // A clip that ends in the past doesn't need the chunk being written.
        let wait = if skip_end >= self.segment_seconds { 0 } else { self.segment_seconds as u64 * 2 + 2 };
        let deadline = Instant::now() + Duration::from_secs(wait);
        while Instant::now() < deadline && self.segments().last().is_some_and(|(i, _)| *i <= current) {
            std::thread::sleep(Duration::from_millis(50));
        }

        // Hard-link the chunks into a staging folder (instant, no copying), so the
        // buffer lock is held only for a moment and the concat can take its time.
        let staging = self.dir.with_file_name(format!("staging_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&staging);
        std::fs::create_dir_all(&staging)?;
        // Whole chunks only: round the skipped tail down, so the end is never cut short.
        let skip = (skip_end / self.segment_seconds) as u64;
        let last = current.saturating_sub(skip);
        let count = clip_seconds.saturating_sub(skip_end).div_ceil(self.segment_seconds).max(1) as usize;
        let mut list = String::new();
        let mut end = None;
        {
            let _g = self.lock.lock().unwrap();
            let segs: Vec<_> = self.segments().into_iter().filter(|(i, _)| *i <= last).collect();
            for (_, src) in &segs[segs.len().saturating_sub(count)..] {
                end = std::fs::metadata(src).and_then(|m| m.modified()).ok();
                let dst = staging.join(src.file_name().unwrap());
                if std::fs::hard_link(src, &dst).is_err() {
                    std::fs::copy(src, &dst)?;
                }
                let p = dst.to_string_lossy().replace('\\', "/").replace('\'', "'\\''");
                list.push_str(&format!("file '{p}'\n"));
            }
        }
        if list.is_empty() {
            bail!("no completed segments to save");
        }
        Ok((staging, list, end))
    }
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
        let (staging, list, end) = b.collect(29, 20, 5).unwrap();
        let got: Vec<&str> = list.lines().map(|l| &l[l.len() - 13..l.len() - 4]).collect();
        let want: Vec<String> = (20..28).map(|i| format!("_{i:08}")).collect();
        assert_eq!(got, want.iter().map(|s| &s[..]).collect::<Vec<_>>());
        // The clip ends when its last chunk (27) was last written.
        assert_eq!(end, std::fs::metadata(b.path_of(27)).and_then(|m| m.modified()).ok());
        let _ = std::fs::remove_dir_all(&staging);
        let _ = std::fs::remove_dir_all(&d);
    }
}
