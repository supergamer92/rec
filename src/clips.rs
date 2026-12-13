//! Clip library backend: listing, MP4 metadata, thumbnails, trimming and the
//! Windows integrations (clipboard, recycle bin, Explorer).

use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::fs::File;
use std::hash::{Hash, Hasher};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

#[derive(Serialize, Clone)]
pub struct Clip {
    pub path: String,
    pub name: String,
    pub game: String,
    pub size: u64,
    /// Unix milliseconds.
    pub modified: u64,
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    /// Cache key for the thumbnail (changes when the file changes).
    pub key: String,
    /// Seconds into the clip where kills happened (see markers.rs).
    pub kills: Vec<f64>,
    /// Starred: a favourite, which the storage limit never deletes.
    pub starred: bool,
}

/// All .mp4 files in `root` and its immediate subfolders (one per game), newest first.
pub fn list(root: &Path) -> Vec<Clip> {
    let mut out = Vec::new();
    let kills = crate::markers::all();
    let stars = crate::markers::starred();
    let mut visit = |dir: &Path, game: &str| {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("mp4")) {
                if let Some(mut c) = clip_info(&p, game) {
                    c.kills = crate::markers::of(&kills, &p).to_vec();
                    c.starred = crate::markers::is_starred(&stars, &p);
                    out.push(c);
                }
            }
        }
    };
    visit(root, "");
    for e in std::fs::read_dir(root).into_iter().flatten().flatten() {
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            let game = e.file_name().to_string_lossy().into_owned();
            visit(&e.path(), &game);
        }
    }
    out.sort_by(|a, b| b.modified.cmp(&a.modified));
    out
}

pub fn clip_info(p: &Path, game: &str) -> Option<Clip> {
    let meta = std::fs::metadata(p).ok()?;
    let modified = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64;
    let (duration, width, height) = mp4_info(p).unwrap_or((0.0, 0, 0));
    let name = p.file_stem()?.to_string_lossy().into_owned();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (p, meta.len(), modified).hash(&mut h);
    Some(Clip {
        path: p.to_string_lossy().into_owned(),
        game: if game.is_empty() { "Clips".into() } else { game.into() },
        name,
        size: meta.len(),
        modified,
        duration,
        width,
        height,
        key: format!("{:016x}", h.finish()),
        kills: Vec::new(),
        starred: false,
    })
}

/// Duration and video size straight from the MP4 boxes (instant, no ffmpeg).
pub fn mp4_info(path: &Path) -> Option<(f64, u32, u32)> {
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    // Find the top-level `moov` box.
    let mut pos = 0u64;
    let moov = loop {
        if pos + 8 > len {
            return None;
        }
        f.seek(SeekFrom::Start(pos)).ok()?;
        let mut hdr = [0u8; 16];
        f.read_exact(&mut hdr[..8]).ok()?;
        let mut size = u32::from_be_bytes(hdr[0..4].try_into().ok()?) as u64;
        let mut header = 8;
        if size == 1 {
            f.read_exact(&mut hdr[8..16]).ok()?;
            size = u64::from_be_bytes(hdr[8..16].try_into().ok()?);
            header = 16;
        } else if size == 0 {
            size = len - pos;
        }
        if size < header {
            return None;
        }
        if &hdr[4..8] == b"moov" {
            let body = (size - header).min(32 << 20) as usize;
            let mut buf = vec![0u8; body];
            f.read_exact(&mut buf).ok()?;
            break buf;
        }
        pos += size;
    };

    let mut duration = 0.0;
    let (mut w, mut h) = (0, 0);
    for (kind, body) in boxes(&moov) {
        match kind {
            b"mvhd" => {
                let v = *body.first()?;
                let (ts, dur) = if v == 1 {
                    (be32(body, 20)? as f64, be64(body, 24)? as f64)
                } else {
                    (be32(body, 12)? as f64, be32(body, 16)? as f64)
                };
                if ts > 0.0 {
                    duration = dur / ts;
                }
            }
            b"trak" if w == 0 => {
                for (k, tkhd) in boxes(body) {
                    if k == b"tkhd" {
                        let off = if tkhd.first() == Some(&1) { 88 } else { 76 };
                        w = be32(tkhd, off).unwrap_or(0) >> 16;
                        h = be32(tkhd, off + 4).unwrap_or(0) >> 16;
                    }
                }
            }
            _ => {}
        }
    }
    Some((duration, w, h))
}

fn boxes(mut data: &[u8]) -> Vec<(&[u8; 4], &[u8])> {
    let mut v = Vec::new();
    while data.len() >= 8 {
        let size = u32::from_be_bytes(data[0..4].try_into().unwrap()) as usize;
        let kind: &[u8; 4] = data[4..8].try_into().unwrap();
        let size = if size == 0 { data.len() } else { size };
        if size < 8 || size > data.len() {
            break;
        }
        v.push((kind, &data[8..size]));
        data = &data[size..];
    }
    v
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}
fn be64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

pub fn thumb_dir() -> PathBuf {
    crate::config::cache_dir().join("thumbs")
}

pub fn thumb_path(key: &str) -> PathBuf {
    thumb_dir().join(format!("{key}.jpg"))
}

/// One ffmpeg launch for a whole batch (launching ffmpeg costs ~1s on its own).
/// Grabs a frame 3s before the end: that's right around when you hit the hotkey.
pub fn generate_thumbs(ffmpeg: &Path, items: &[(PathBuf, PathBuf)]) {
    if items.is_empty() {
        return;
    }
    let _ = std::fs::create_dir_all(thumb_dir());
    let mut cmd = crate::recorder::ffmpeg_cmd(ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
    for (src, _) in items {
        cmd.args(["-sseof", "-3", "-i"]).arg(src);
    }
    for (i, (_, dst)) in items.iter().enumerate() {
        cmd.args(["-map", &format!("{i}:v:0"), "-frames:v", "1", "-vf", "scale=480:-2", "-q:v", "4"]).arg(dst);
    }
    let _ = cmd.output();
}

/// H.264 encoders to try, best first: the GPU the recorder picked (encoder.txt),
/// or every GPU family if it hasn't run yet; the CPU encoder is the last resort.
fn h264_encoders() -> Vec<&'static str> {
    let preferred = std::fs::read_to_string(crate::config::app_dir().join("encoder.txt")).unwrap_or_default();
    let mut v = match () {
        _ if preferred.contains("nvenc") => vec!["h264_nvenc"],
        _ if preferred.contains("amf") => vec!["h264_amf"],
        _ if preferred.contains("qsv") => vec!["h264_qsv"],
        _ if preferred.trim().is_empty() => vec!["h264_nvenc", "h264_amf", "h264_qsv"],
        _ => vec![],
    };
    v.push("libx264");
    v
}

/// Shrinks a saved clip to `height` lines (same shape) in place, on the graphics
/// card where it can: decode, resize and encode all stay on an NVIDIA GPU. Audio is
/// copied as is. Ok(false) if the clip is already that small. If anything fails the
/// full-size clip stays.
pub fn shrink(ffmpeg: &Path, cfg: &crate::config::Config, encoder: &str, clip: &Path, height: u32) -> Result<bool> {
    let (_, h) = crate::buffer::video_size(ffmpeg, clip).context("can't read the clip's size")?;
    if h <= height {
        return Ok(false);
    }
    let dir = std::env::temp_dir().join("rec");
    std::fs::create_dir_all(&dir)?;
    let tmp = dir.join(format!("shrink-{}.mp4", std::process::id()));
    let (_, venc) = crate::recorder::pipeline(cfg, encoder, cfg.fps, 0);
    let mut cmd = crate::recorder::ffmpeg_cmd(ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
    if encoder.ends_with("_nvenc") {
        cmd.args(["-hwaccel", "cuda", "-hwaccel_output_format", "cuda", "-i"]).arg(clip);
        cmd.args(["-vf", &format!("scale_cuda=-2:{height}")]);
    } else {
        cmd.args(["-hwaccel", "d3d11va", "-i"]).arg(clip);
        cmd.args(["-vf", &format!("scale=-2:{height}:flags=bicubic,format=nv12")]);
    }
    cmd.args(["-map", "0", "-c", "copy"]).args(&venc).args(["-movflags", "+faststart"]).arg(&tmp);
    let out = cmd.stdin(std::process::Stdio::null()).output()?;
    if !out.status.success() {
        let _ = std::fs::remove_file(&tmp);
        bail!("ffmpeg: {}", String::from_utf8_lossy(&out.stderr).lines().last().unwrap_or("failed"));
    }
    // Swap it in (a copy if the temp folder is on another drive).
    if std::fs::rename(&tmp, clip).is_err() {
        let copied = std::fs::copy(&tmp, clip);
        let _ = std::fs::remove_file(&tmp);
        copied.context("the clip is in use")?;
    }
    Ok(true)
}

/// The watermark for a `h`-line video as a PNG file, and its margin from the edges.
fn logo_file(h: u32) -> Result<(PathBuf, u32)> {
    let dir = std::env::temp_dir().join("rec");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("logo-{h}.png"));
    let (png, margin) = crate::logo::watermark(h);
    std::fs::write(&path, png)?;
    Ok((path, margin))
}

fn kill_process(pid: u32) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !h.is_null() {
            TerminateProcess(h, 1);
            CloseHandle(h);
        }
    }
}

/// Overlay position: bottom right, `margin` px in.
fn corner(margin: u32) -> String {
    format!("x=main_w-overlay_w-{margin}:y=main_h-overlay_h-{margin}")
}

/// Runs an ffmpeg that was given `-progress pipe:1`, reporting 0..1 as it goes.
/// `started` gets its process id.
fn run_with_progress(cmd: &mut std::process::Command, duration: f64, on_progress: &impl Fn(f32), started: impl FnOnce(u32)) -> Result<(), String> {
    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("can't start ffmpeg: {e}"))?;
    started(child.id());
    // ffmpeg reports "out_time_us=<n>" lines on stdout as it goes.
    if let Some(out) = child.stdout.take() {
        use std::io::BufRead;
        for line in std::io::BufReader::new(out).lines().map_while(|l| l.ok()) {
            if let Some(us) = line.strip_prefix("out_time_us=").and_then(|v| v.trim().parse::<f64>().ok()) {
                on_progress(((us / 1e6) / duration.max(0.1)).clamp(0.0, 1.0) as f32);
            }
        }
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if out.status.success() { Ok(()) } else { Err(String::from_utf8_lossy(&out.stderr).trim().to_string()) }
}

/// Seconds of footage a montage keeps before and after each kill.
const MONTAGE_BEFORE: f64 = 3.0;
const MONTAGE_AFTER: f64 = 1.5;

/// The stretches of a clip `duration` s long a montage keeps for `kills`: each
/// kill with a little before and after, with stretches that touch merged.
fn kill_windows(kills: &[f64], duration: f64) -> Vec<(f64, f64)> {
    let mut k: Vec<f64> = kills.iter().copied().filter(|t| (0.0..=duration).contains(t)).collect();
    k.sort_by(f64::total_cmp);
    let mut out: Vec<(f64, f64)> = Vec::new();
    for t in k {
        let (a, b) = ((t - MONTAGE_BEFORE).max(0.0), (t + MONTAGE_AFTER).min(duration));
        match out.last_mut() {
            Some(last) if a <= last.1 + 0.5 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

fn has_audio(ffmpeg: &Path, file: &Path) -> bool {
    let out = crate::recorder::ffmpeg_cmd(ffmpeg).arg("-hide_banner").arg("-i").arg(file).output();
    out.is_ok_and(|o| String::from_utf8_lossy(&o.stderr).contains("Audio:"))
}

/// A highlight video of every kill in `clips` (oldest clip first): each kill from a
/// few seconds before to just after, back to back, at the size and frame rate of the
/// biggest clip. Saved next to the clips (or in "Montages" when they're from
/// different games), with markers where its kills are. Re-encoded on the graphics
/// card where it can, since the cuts don't land on keyframes.
pub fn montage(ffmpeg: &Path, clips: &[PathBuf], quality: u32, on_progress: impl Fn(f32)) -> Result<PathBuf> {
    let markers = crate::markers::all();
    let mut pieces = Vec::new(); // (clip, start, end, kills inside, relative to start)
    let (mut w, mut h) = (0, 0);
    for c in clips {
        let Some((duration, cw, ch)) = mp4_info(c) else { continue };
        let kills = crate::markers::of(&markers, c);
        for (a, b) in kill_windows(kills, duration) {
            let inside = kills.iter().filter(|t| (a..=b).contains(*t)).map(|t| t - a).collect::<Vec<_>>();
            pieces.push((c.clone(), a, b, inside));
        }
        if !kill_windows(kills, duration).is_empty() && ch > h {
            (w, h) = (cw, ch);
        }
    }
    if pieces.is_empty() {
        bail!("no kills in these clips");
    }
    let (w, h) = if w == 0 { (1920, 1080) } else { (w & !1, h & !1) };
    let total: f64 = pieces.iter().map(|p| p.2 - p.1).sum();

    // Where it goes: with the clips if they're all in one folder (one game).
    let dirs: std::collections::BTreeSet<_> = pieces.iter().filter_map(|p| p.0.parent().map(Path::to_path_buf)).collect();
    let root = crate::config::Config::load().0.output_dir;
    let (dir, name) = match dirs.iter().next() {
        Some(d) if dirs.len() == 1 => (d.clone(), d.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "Montage".into())),
        _ => (root.join("Montages"), "Montage".to_string()),
    };
    std::fs::create_dir_all(&dir)?;
    let stamp = chrono::Local::now().format("%Y-%m-%d %H-%M-%S");
    let out = dir.join(format!("{name} {stamp} montage.mp4"));
    let tmp = dir.join(format!("{name} {stamp} montage.part.mp4"));

    let mut last_err = String::new();
    for enc in h264_encoders() {
        let mut cmd = crate::recorder::ffmpeg_cmd(ffmpeg);
        cmd.args(["-hide_banner", "-loglevel", "error", "-nostats", "-progress", "pipe:1", "-y"]);
        let mut graph = String::new();
        let mut inputs = 0;
        let mut joins = String::new();
        for (i, (clip, a, b, _)) in pieces.iter().enumerate() {
            let len = b - a;
            cmd.args(["-ss", &format!("{a:.3}"), "-t", &format!("{len:.3}"), "-i"]).arg(clip);
            let v = inputs;
            inputs += 1;
            let audio = if has_audio(ffmpeg, clip) {
                format!("[{v}:a:0]")
            } else {
                cmd.args(["-f", "lavfi", "-t", &format!("{len:.3}"), "-i", "anullsrc=r=48000:cl=stereo"]);
                inputs += 1;
                format!("[{}:a]", inputs - 1)
            };
            let fade_out = (len - 0.06).max(0.0);
            graph.push_str(&format!(
                "[{v}:v:0]scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1,fps=60,format=yuv420p,setpts=PTS-STARTPTS[v{i}];                 {audio}aresample=48000,aformat=channel_layouts=stereo,asetpts=PTS-STARTPTS,afade=t=in:d=0.04,afade=t=out:st={fade_out:.3}:d=0.06[a{i}];"
            ));
            joins.push_str(&format!("[v{i}][a{i}]"));
        }
        graph.push_str(&format!("{joins}concat=n={}:v=1:a=1[v][a]", pieces.len()));
        cmd.args(["-filter_complex", &graph, "-map", "[v]", "-map", "[a]", "-c:v", enc]);
        let q = quality.to_string();
        match enc {
            "h264_nvenc" => cmd.args(["-preset", "p5", "-tune", "hq", "-rc", "vbr", "-cq", &q, "-b:v", "0"]),
            "libx264" => cmd.args(["-preset", "veryfast", "-crf", &q]),
            _ => cmd.args(["-q:v", &q]),
        };
        cmd.args(["-c:a", "aac", "-b:a", "192k", "-movflags", "+faststart"]).arg(&tmp);
        match run_with_progress(&mut cmd, total, &on_progress, |_| {}) {
            Ok(()) => {
                std::fs::rename(&tmp, &out)?;
                // Its kills, where they landed.
                let mut at = 0.0;
                let mut kills = Vec::new();
                for (_, a, b, inside) in &pieces {
                    kills.extend(inside.iter().map(|t| at + t));
                    at += b - a;
                }
                crate::markers::set(&out, &kills);
                return Ok(out);
            }
            Err(e) => last_err = e,
        }
        let _ = std::fs::remove_file(&tmp);
    }
    bail!("couldn't make the montage: {last_err}")
}

/// A copy of `src` with the logo in the bottom right, for the clipboard. Saved clips
/// stay clean; the logo goes on what you share. Same resolution, at the recording's
/// `quality`, made on the graphics card where it can (an NVIDIA card never sends a
/// frame through the CPU). Reused until the clip changes.
///
/// It's a full decode + encode (the logo is on every frame), so the hardware sets
/// the pace: ~5 s for 30 s of 1440p60 on an RTX 4060, about the decoder's limit.
/// Splitting it into parallel chunks doesn't help (one decoder, one encoder chip).
/// So it's done ahead of time where possible: `ahead` = a guess made in the
/// background (a clip was opened), which a real copy of another clip cancels
/// rather than wait behind.
pub fn with_logo(ffmpeg: &Path, src: &Path, quality: u32, ahead: bool, on_progress: impl Fn(f32)) -> Result<PathBuf> {
    static BUSY: std::sync::Mutex<()> = std::sync::Mutex::new(());
    // The guess being made right now: (clip, ffmpeg's process id).
    static AHEAD: std::sync::Mutex<Option<(PathBuf, u32)>> = std::sync::Mutex::new(None);
    // Every request bumps this; a guess still waiting its turn when a newer request
    // has come in gives up (you've moved on to another clip).
    static LATEST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let me = LATEST.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    // A newer request beats a guess for another clip that's running.
    {
        let mut a = AHEAD.lock().unwrap_or_else(|e| e.into_inner());
        if a.as_ref().is_some_and(|(p, _)| p != src) {
            if let Some((_, pid)) = a.take() {
                kill_process(pid);
            }
        }
    }
    let _guard = BUSY.lock().unwrap_or_else(|e| e.into_inner());
    if ahead && LATEST.load(std::sync::atomic::Ordering::SeqCst) != me {
        bail!("stopped");
    }

    let meta = std::fs::metadata(src).context("clip not found")?;
    let mut hs = std::collections::hash_map::DefaultHasher::new();
    src.hash(&mut hs);
    let dir = share_dir().join(format!("{:08x}-logo", hs.finish() as u32));
    let dst = dir.join(src.file_name().context("bad file name")?);
    if let (Ok(m), Ok(st)) = (std::fs::metadata(&dst), meta.modified()) {
        if m.modified().is_ok_and(|t| t >= st) {
            return Ok(dst);
        }
    }
    // Size from the file's own header: no extra ffmpeg launch (~0.5 s).
    let (duration, w, h) = match mp4_info(src) {
        Some((d, w, h)) if w > 0 && h > 0 => (d, w, h),
        Some((d, ..)) => {
            let (w, h) = crate::buffer::video_size(ffmpeg, src).context("can't read the clip's size")?;
            (d, w, h)
        }
        None => bail!("can't read this clip"),
    };
    cleanup_shares();
    std::fs::create_dir_all(&dir)?;
    let tmp = dir.join("encoding.part.mp4");
    let (png, margin) = logo_file(h)?;
    let place = corner(margin);
    let mut last_err = String::new();
    for enc in h264_encoders() {
        let q = quality.to_string();
        let mut cmd = crate::recorder::ffmpeg_cmd(ffmpeg);
        cmd.args(["-hide_banner", "-loglevel", "error", "-nostats", "-progress", "pipe:1", "-y"]);
        if enc == "h264_nvenc" {
            cmd.args(["-hwaccel", "cuda", "-hwaccel_output_format", "cuda", "-i"]).arg(src).arg("-i").arg(&png);
            // overlay_cuda wants planar yuv420p under a yuva420p overlay, and hands on
            // frames padded to a multiple of 32 lines (1080 -> 1088): mark the padding
            // as cropped so players hide it.
            cmd.args(["-filter_complex", &format!("[1:v]format=yuva420p,hwupload_cuda[l];[0:v]scale_cuda=format=yuv420p[m];[m][l]overlay_cuda={place}[v]")]);
            let (pw, ph) = (w.next_multiple_of(32) - w, h.next_multiple_of(32) - h);
            if pw + ph > 0 {
                cmd.args(["-bsf:v", &format!("h264_metadata=crop_right={pw}:crop_bottom={ph}")]);
            }
            // p1, the fastest preset: ~40% quicker than p4 and measured no worse
            // here (SSIM 0.9925 vs 0.9913 against the clip), files ~10% bigger.
            cmd.args(["-c:v", enc, "-preset", "p1", "-tune", "hq", "-rc", "vbr", "-cq", &q, "-b:v", "0"]);
        } else {
            cmd.args(["-hwaccel", "auto", "-i"]).arg(src).arg("-i").arg(&png);
            cmd.args(["-filter_complex", &format!("[0:v][1:v]overlay={place},format=yuv420p[v]"), "-c:v", enc]);
            match enc {
                "libx264" => cmd.args(["-preset", "veryfast", "-crf", &q]),
                _ => cmd.args(["-q:v", &q]),
            };
        }
        // Just the main mix (the separate game/mic tracks are for editing), and no
        // +faststart: moving the index to the front rewrites the whole file (~1 s),
        // and players and Discord read it from the end just fine.
        cmd.args(["-map", "[v]", "-map", "0:a:0?", "-c:a", "copy"]).arg(&tmp);
        let started = |pid| {
            if ahead {
                *AHEAD.lock().unwrap_or_else(|e| e.into_inner()) = Some((src.to_path_buf(), pid));
            }
        };
        let result = run_with_progress(&mut cmd, duration, &on_progress, started);
        if ahead {
            let mut a = AHEAD.lock().unwrap_or_else(|e| e.into_inner());
            if a.as_ref().is_some_and(|(p, _)| p == src) {
                *a = None;
            }
        }
        if result.is_err() && ahead {
            // Cancelled for a real copy (or failed): don't try other encoders.
            let _ = std::fs::remove_file(&tmp);
            bail!("stopped");
        }
        match result {
            Ok(()) => {
                let _ = std::fs::remove_file(&dst);
                std::fs::rename(&tmp, &dst)?;
                return Ok(dst);
            }
            Err(e) => {
                last_err = e;
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }
    bail!("couldn't add the logo: {last_err}")
}

/// Frame-accurate trim. Re-encodes (on the GPU when possible) because stream-copy
/// cuts can only land on keyframes, every 2 seconds.
pub fn trim(ffmpeg: &Path, src: &Path, start: f64, end: f64) -> Result<PathBuf> {
    if end - start < 0.2 {
        bail!("selection is too short");
    }
    let stem = src.file_stem().context("bad file name")?.to_string_lossy();
    let dir = src.parent().context("bad path")?;
    let mut dst = dir.join(format!("{stem} (trim).mp4"));
    let mut n = 2;
    while dst.exists() {
        dst = dir.join(format!("{stem} (trim {n}).mp4"));
        n += 1;
    }
    let encoders = h264_encoders();
    let mut last_err = String::new();
    for enc in encoders {
        let mut cmd = crate::recorder::ffmpeg_cmd(ffmpeg);
        cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-ss", &format!("{start:.3}"), "-to", &format!("{end:.3}"), "-i"])
            .arg(src)
            .args(["-map", "0:v:0", "-map", "0:a?", "-c:v", enc]);
        match enc {
            "h264_nvenc" => cmd.args(["-preset", "p5", "-rc", "vbr", "-cq", "20", "-b:v", "0"]),
            "libx264" => cmd.args(["-preset", "veryfast", "-crf", "20"]),
            _ => cmd.args(["-q:v", "20"]),
        };
        let out = cmd.args(["-pix_fmt", "yuv420p", "-c:a", "aac", "-b:a", "192k", "-movflags", "+faststart"]).arg(&dst).output()?;
        if out.status.success() {
            return Ok(dst);
        }
        last_err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let _ = std::fs::remove_file(&dst);
    }
    bail!("trim failed: {last_err}")
}

/// Discord's upload limit without Nitro is 10 MB; aim a little under so muxing
/// overhead and encoder drift never push us over.
pub const DISCORD_LIMIT: u64 = 10_000_000;
const SHARE_TARGET: f64 = 9_000_000.0;
const SHARE_AUDIO_BPS: f64 = 96_000.0;

pub fn share_dir() -> PathBuf {
    crate::config::cache_dir().join("share")
}

/// Picks output height/fps for a video bitrate: fewer pixels look much better
/// than starving a 1080p60 encode.
fn share_shape(vbps: f64, src_h: u32) -> (u32, u32) {
    let (h, fps) = match vbps {
        v if v >= 5_500_000.0 => (1080, 60),
        v if v >= 3_000_000.0 => (720, 60),
        v if v >= 1_500_000.0 => (720, 30),
        v if v >= 750_000.0 => (540, 30),
        _ => (360, 30),
    };
    (h.min(src_h.max(2)), fps)
}

/// Makes a copy of `src` that fits Discord's free upload limit and returns its
/// path. Clips that already fit are returned as-is (instant). Otherwise it
/// re-encodes on the GPU at a bitrate computed from the duration, resized to
/// suit that bitrate, and retries lower if the result still lands over.
/// Copies live in %LOCALAPPDATA%\Rec\share and are reused until the clip changes.
pub fn share_discord(ffmpeg: &Path, src: &Path, on_progress: impl Fn(f32)) -> Result<PathBuf> {
    static BUSY: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = BUSY.lock().unwrap_or_else(|e| e.into_inner());

    let meta = std::fs::metadata(src).context("clip not found")?;
    if meta.len() <= DISCORD_LIMIT {
        // Small already: just the logo, at full quality, if that still fits.
        let stamped = with_logo(ffmpeg, src, crate::config::Config::load().0.quality, false, &on_progress)?;
        if std::fs::metadata(&stamped).is_ok_and(|m| m.len() <= DISCORD_LIMIT) {
            return Ok(stamped);
        }
    }
    let (duration, _w, src_h) = mp4_info(src).context("can't read this clip")?;
    if duration < 0.5 {
        bail!("clip is too short");
    }

    // Keep the clip's own file name (Discord shows it); a per-file subfolder
    // keeps two games' "Highlights.mp4" apart.
    let mut h = std::collections::hash_map::DefaultHasher::new();
    src.hash(&mut h);
    let dir = share_dir().join(format!("{:08x}", h.finish() as u32));
    let name = src.file_name().context("bad file name")?;
    let dst = dir.join(name);
    let src_time = meta.modified().ok();
    if let (Ok(m), Some(st)) = (std::fs::metadata(&dst), src_time) {
        if m.len() <= DISCORD_LIMIT && m.modified().map(|t| t >= st).unwrap_or(false) {
            return Ok(dst);
        }
    }
    cleanup_shares();
    std::fs::create_dir_all(&dir)?;
    let tmp = dir.join("encoding.part.mp4");

    let encoders = h264_encoders();

    let total_bps = SHARE_TARGET * 8.0 / duration;
    let mut vbps = (total_bps - SHARE_AUDIO_BPS) * 0.97;
    if vbps < 150_000.0 {
        bail!("too long for 10 MB. Trim it first");
    }
    let mut last_err = String::new();
    let mut enc_i = 0;
    for _attempt in 0..6 {
        let Some(&enc) = encoders.get(enc_i) else { break };
        let (height, fps) = share_shape(vbps, src_h);
        let (png, margin) = logo_file(height)?;
        let b = format!("{}", vbps as u64);
        let max = format!("{}", (vbps * 1.25) as u64);
        let buf = format!("{}", (vbps * 2.0) as u64);
        let mut cmd = crate::recorder::ffmpeg_cmd(ffmpeg);
        cmd.args(["-hide_banner", "-loglevel", "error", "-nostats", "-progress", "pipe:1", "-y", "-hwaccel", "auto", "-i"])
            .arg(src)
            .arg("-i")
            .arg(&png)
            .arg("-filter_complex")
            .arg(format!("[0:v:0]scale=-2:{height}:flags=bicubic,fps={fps}[s];[s][1:v]overlay={}[v]", corner(margin)))
            .args(["-map", "[v]", "-map", "0:a:0?", "-c:v", enc]);
        match enc {
            "h264_nvenc" => cmd.args(["-preset", "p6", "-tune", "hq", "-rc", "vbr", "-multipass", "qres", "-spatial-aq", "1"]),
            "h264_amf" => cmd.args(["-quality", "quality", "-rc", "vbr_peak"]),
            "h264_qsv" => cmd.args(["-preset", "slower"]),
            _ => cmd.args(["-preset", "fast"]),
        };
        cmd.args(["-b:v", &b, "-maxrate", &max, "-bufsize", &buf, "-g", &format!("{}", fps * 4)])
            .args(["-pix_fmt", "yuv420p", "-c:a", "aac", "-b:a", "96k", "-ac", "2", "-movflags", "+faststart"])
            .arg(&tmp)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn().context("can't start ffmpeg")?;
        // ffmpeg reports "out_time_us=<n>" lines on stdout as it goes.
        if let Some(out) = child.stdout.take() {
            use std::io::BufRead;
            for line in std::io::BufReader::new(out).lines().map_while(|l| l.ok()) {
                if let Some(us) = line.strip_prefix("out_time_us=").and_then(|v| v.trim().parse::<f64>().ok()) {
                    on_progress(((us / 1e6) / duration).clamp(0.0, 1.0) as f32);
                }
            }
        }
        let out = child.wait_with_output()?;
        if !out.status.success() {
            last_err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let _ = std::fs::remove_file(&tmp);
            enc_i += 1; // GPU encoder refused (busy/unsupported): fall back
            continue;
        }
        let size = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(u64::MAX);
        if size <= DISCORD_LIMIT {
            let _ = std::fs::remove_file(&dst);
            std::fs::rename(&tmp, &dst)?;
            return Ok(dst);
        }
        // Over: scale the bitrate by how far off we were, plus a margin.
        vbps *= SHARE_TARGET / size as f64 * 0.9;
        last_err = format!("came out at {:.1} MB", size as f64 / 1e6);
        let _ = std::fs::remove_file(&tmp);
    }
    bail!("couldn't fit it under 10 MB ({last_err})")
}

/// Share copies are only needed until they're pasted: drop ones older than a day,
/// and the oldest beyond 1 GB (opening clips makes logo'd copies ahead of time, each
/// about as big as its clip). Also run when the clips window opens.
pub fn cleanup_shares() {
    const CAP: u64 = 1 << 30;
    let mut files: Vec<(PathBuf, u64, std::time::SystemTime)> = std::fs::read_dir(share_dir())
        .into_iter()
        .flatten()
        .flatten()
        .flat_map(|d| std::fs::read_dir(d.path()).into_iter().flatten().flatten())
        .filter_map(|f| {
            let m = f.metadata().ok()?;
            Some((f.path(), m.len(), m.modified().ok()?))
        })
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.2));
    let mut total = 0;
    for (p, len, _) in files {
        total += len;
        if total > CAP {
            let _ = std::fs::remove_file(p);
        }
    }
    cleanup_old_shares();
}

fn cleanup_old_shares() {
    let Ok(dirs) = std::fs::read_dir(share_dir()) else { return };
    let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(24 * 3600);
    for d in dirs.flatten() {
        let Ok(files) = std::fs::read_dir(d.path()) else { continue };
        for f in files.flatten() {
            if f.metadata().and_then(|m| m.modified()).map(|t| t < cutoff).unwrap_or(false) {
                let _ = std::fs::remove_file(f.path());
            }
        }
        let _ = std::fs::remove_dir(d.path()); // only succeeds when empty
    }
}

pub fn rename(src: &Path, new_name: &str) -> Result<PathBuf> {
    let clean: String = new_name.chars().filter(|c| !r#"<>:"/\|?*"#.contains(*c) && !c.is_control()).collect();
    let clean = clean.trim().trim_end_matches('.');
    if clean.is_empty() {
        bail!("name can't be empty");
    }
    let dst = src.with_file_name(format!("{clean}.mp4"));
    if dst != src && dst.exists() {
        bail!("a clip with that name already exists");
    }
    std::fs::rename(src, &dst)?;
    Ok(dst)
}

fn wide_multi(paths: &[&Path]) -> Vec<u16> {
    let mut v: Vec<u16> = Vec::new();
    for p in paths {
        v.extend(p.as_os_str().to_string_lossy().encode_utf16());
        v.push(0);
    }
    v.push(0);
    v
}

/// Every clip under `root` (and its game folders) as (path, size, modified), oldest
/// first. Just a directory walk, no file reads.
fn clip_files(root: &Path) -> Vec<(PathBuf, u64, std::time::SystemTime)> {
    let mut out = Vec::new();
    let mut visit = |dir: &Path| {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("mp4")) {
                if let Ok(m) = e.metadata() {
                    out.push((p, m.len(), m.modified().unwrap_or(UNIX_EPOCH)));
                }
            }
        }
    };
    visit(root);
    for e in std::fs::read_dir(root).into_iter().flatten().flatten() {
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            visit(&e.path());
        }
    }
    out.sort_by_key(|c| c.2);
    out
}

/// How many clips there are under `root` and the space they take.
pub fn usage(root: &Path) -> (usize, u64) {
    let files = clip_files(root);
    (files.len(), files.iter().map(|c| c.1).sum())
}

/// The clips to remove (oldest first) to get `root` under `limit` bytes, never `keep`.
/// Starred clips count toward the limit but are never picked.
fn over_limit(files: &[(PathBuf, u64, std::time::SystemTime)], limit: u64, keep: &Path, starred: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    let mut total: u64 = files.iter().map(|c| c.1).sum();
    let mut out = Vec::new();
    for (p, size, _) in files {
        if total <= limit {
            break;
        }
        if p != keep && !starred(p) {
            total -= size;
            out.push(p.clone());
        }
    }
    out
}

/// Keeps the clips folder under `limit_gb` by sending the oldest clips to the Recycle
/// Bin. The clip just saved (`keep`) always stays. Returns how many went.
pub fn enforce_limit(root: &Path, limit_gb: u32, keep: &Path) -> usize {
    if limit_gb == 0 {
        return 0;
    }
    let stars = crate::markers::starred();
    let doomed = over_limit(&clip_files(root), limit_gb as u64 * 1_073_741_824, keep, |p| crate::markers::is_starred(&stars, p));
    let mut n = 0;
    for p in &doomed {
        match recycle(p) {
            Ok(()) => n += 1,
            Err(e) => crate::log!("storage limit: couldn't remove {}: {e:#}", p.display()),
        }
    }
    if n > 0 {
        crate::log!("storage limit: moved {n} old clip(s) to the Recycle Bin");
    }
    n
}

/// Sends the file to the Recycle Bin (recoverable), not a permanent delete.
pub fn recycle(path: &Path) -> Result<()> {
    use windows_sys::Win32::UI::Shell::*;
    let from = wide_multi(&[path]);
    let mut op: SHFILEOPSTRUCTW = unsafe { std::mem::zeroed() };
    op.wFunc = FO_DELETE;
    op.pFrom = from.as_ptr();
    op.fFlags = (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI) as u16;
    let r = unsafe { SHFileOperationW(&mut op) };
    if r != 0 {
        bail!("couldn't delete (error {r})");
    }
    Ok(())
}

/// Puts the file on the clipboard as a file (CF_HDROP), so Ctrl+V in Discord,
/// Explorer, etc. pastes the actual video.
pub fn copy_to_clipboard(path: &Path) -> Result<()> {
    use windows_sys::Win32::System::DataExchange::*;
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::Memory::*;
    use windows_sys::Win32::UI::Shell::DROPFILES;
    const CF_HDROP: u32 = 15;
    let files = wide_multi(&[path]);
    let header = std::mem::size_of::<DROPFILES>();
    let bytes = header + files.len() * 2;
    unsafe {
        let mem = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if mem.is_null() {
            bail!("out of memory");
        }
        let p = GlobalLock(mem) as *mut u8;
        let df = DROPFILES { pFiles: header as u32, pt: std::mem::zeroed(), fNC: 0, fWide: 1 };
        std::ptr::write_unaligned(p as *mut DROPFILES, df);
        std::ptr::copy_nonoverlapping(files.as_ptr() as *const u8, p.add(header), files.len() * 2);
        GlobalUnlock(mem);
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            GlobalFree(mem);
            bail!("clipboard is busy");
        }
        EmptyClipboard();
        let ok = !SetClipboardData(CF_HDROP, mem as _).is_null();
        CloseClipboard();
        if !ok {
            GlobalFree(mem);
            bail!("couldn't copy");
        }
    }
    Ok(())
}

pub fn reveal(path: &Path) {
    let _ = std::process::Command::new("explorer").arg(format!("/select,{}", path.display())).spawn();
}

pub fn open_default(path: &Path) {
    let _ = std::process::Command::new("explorer").arg(path).spawn();
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn shrinking_a_clip_keeps_its_shape_and_sound() {
        let cfg = crate::config::Config::default();
        let Ok(ffmpeg) = crate::recorder::find_ffmpeg(&cfg) else { return };
        let encoder = crate::recorder::detect_encoder(&ffmpeg, &cfg);
        let dir = std::env::temp_dir().join(format!("rec-shrink-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("clip.mp4");
        let made = crate::recorder::ffmpeg_cmd(&ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc2=s=2560x1440:r=30", "-f", "lavfi", "-i", "sine=f=440"])
            .args(["-t", "2", "-c:v", &encoder, "-pix_fmt", "yuv420p", "-c:a", "aac", "-shortest"])
            .arg(&clip)
            .status()
            .unwrap();
        assert!(made.success());
        assert!(super::shrink(&ffmpeg, &cfg, &encoder, &clip, 1080).unwrap());
        assert_eq!(crate::buffer::video_size(&ffmpeg, &clip), Some((1920, 1080)));
        let info = crate::recorder::ffmpeg_cmd(&ffmpeg).arg("-hide_banner").arg("-i").arg(&clip).output().unwrap();
        assert!(String::from_utf8_lossy(&info.stderr).contains("Audio: aac"));
        // Already small enough: left alone.
        assert!(!super::shrink(&ffmpeg, &cfg, &encoder, &clip, 1080).unwrap());

        // Copying: a logo'd copy, same size (no padding showing), sound kept, the
        // clip itself untouched; asking again reuses it.
        let before = std::fs::read(&clip).unwrap();
        let progress = std::sync::Mutex::new(0.0f32);
        let copy = super::with_logo(&ffmpeg, &clip, 23, false, |p| *progress.lock().unwrap() = p).unwrap();
        assert_ne!(copy, clip);
        assert_eq!(crate::buffer::video_size(&ffmpeg, &copy), Some((1920, 1080)), "padding showing");
        let info = crate::recorder::ffmpeg_cmd(&ffmpeg).arg("-hide_banner").arg("-i").arg(&copy).output().unwrap();
        assert!(String::from_utf8_lossy(&info.stderr).contains("Audio: aac"));
        assert!(*progress.lock().unwrap() > 0.5, "progress reported");
        assert_eq!(std::fs::read(&clip).unwrap(), before);
        let made = std::fs::metadata(&copy).unwrap().modified().unwrap();
        assert_eq!(super::with_logo(&ffmpeg, &clip, 23, false, |_| {}).unwrap(), copy);
        assert_eq!(std::fs::metadata(&copy).unwrap().modified().unwrap(), made);
        // The logo is really there: the bottom-right corner differs from the clip's.
        let corner = |f: &Path| {
            crate::recorder::ffmpeg_cmd(&ffmpeg)
                .args(["-hide_banner", "-loglevel", "error", "-i"])
                .arg(f)
                .args(["-vf", "crop=96:96:in_w-96:in_h-96", "-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "gray", "-"])
                .output()
                .unwrap()
                .stdout
        };
        let (a, b) = (corner(&clip), corner(&copy));
        let diff = a.iter().zip(&b).filter(|(x, y)| x.abs_diff(**y) > 40).count();
        assert!(diff > 100, "no logo in the corner ({diff} px differ)");
        let _ = std::fs::remove_dir_all(copy.parent().unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn storage_limit_removes_oldest_first_and_spares_the_new_clip() {
        let f = |n: &str, size: u64, t: u64| (PathBuf::from(n), size, UNIX_EPOCH + Duration::from_secs(t));
        // Oldest first, as clip_files returns them. 100 total, limit 50.
        let files = [f("a", 30, 1), f("b", 30, 2), f("c", 10, 3), f("new", 30, 4)];
        let none = |_: &Path| false;
        assert_eq!(super::over_limit(&files, 50, Path::new("new"), none), [PathBuf::from("a"), PathBuf::from("b")]);
        assert!(super::over_limit(&files, 100, Path::new("new"), none).is_empty());
        // Even if the new clip alone is over the limit, it stays.
        assert_eq!(super::over_limit(&files, 0, Path::new("new"), none).len(), 3);
        // A starred clip is never picked: the next oldest goes instead.
        let star_a = |p: &Path| p == Path::new("a");
        assert_eq!(super::over_limit(&files, 50, Path::new("new"), star_a), [PathBuf::from("b"), PathBuf::from("c")]);
    }
}

#[cfg(test)]
mod bench {
    /// REC_BENCH_CLIP=<mp4> cargo test logo_speed -- --ignored --nocapture
    #[test]
    #[ignore]
    fn logo_speed() {
        let clip = std::path::PathBuf::from(std::env::var("REC_BENCH_CLIP").unwrap());
        let ffmpeg = std::path::Path::new("ffmpeg");
        let t = std::time::Instant::now();
        let out = super::with_logo(ffmpeg, &clip, 23, false, |_| {}).unwrap();
        println!("with_logo: {:.2}s, {:.1} MB (clip {:.1} MB)", t.elapsed().as_secs_f32(),
            std::fs::metadata(&out).unwrap().len() as f64 / 1e6, std::fs::metadata(&clip).unwrap().len() as f64 / 1e6);
        let t = std::time::Instant::now();
        super::with_logo(ffmpeg, &clip, 23, false, |_| {}).unwrap();
        println!("again (cached): {:.3}s", t.elapsed().as_secs_f32());
        let _ = std::fs::remove_dir_all(out.parent().unwrap());
    }

    #[test]
    fn montage_keeps_each_kill_and_merges_close_ones() {
        let w = super::kill_windows(&[10.0, 12.0, 30.0, 1.0, 59.5], 60.0);
        assert_eq!(w, vec![(0.0, 2.5), (7.0, 13.5), (27.0, 31.5), (56.5, 60.0)]);
        assert!(super::kill_windows(&[], 60.0).is_empty());
    }

    /// Run alone with APPDATA and LOCALAPPDATA pointed at empty folders (it writes
    /// kill markers and reads settings there):
    /// `cargo test montage_of_two_clips -- --ignored`
    #[test]
    #[ignore]
    fn montage_of_two_clips() {
        let ffmpeg = crate::recorder::find_ffmpeg(&crate::config::Config::default()).unwrap();
        let dir = std::env::temp_dir().join(format!("rec-montage-{}", std::process::id())).join("Game");
        std::fs::create_dir_all(&dir).unwrap();
        let make = |name: &str, size: &str, audio: bool| {
            let p = dir.join(name);
            let mut cmd = crate::recorder::ffmpeg_cmd(&ffmpeg);
            cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", &format!("testsrc2=size={size}:rate=60")]);
            if audio {
                cmd.args(["-f", "lavfi", "-i", "sine=f=330", "-c:a", "aac"]);
            }
            assert!(cmd.args(["-t", "20", "-c:v", "libx264", "-pix_fmt", "yuv420p"]).arg(&p).status().unwrap().success());
            p
        };
        let a = make("Game 2026-01-01 10-00-00.mp4", "1280x720", true);
        let b = make("Game 2026-01-01 10-05-00.mp4", "640x360", false);
        crate::markers::set(&a, &[5.0, 6.0, 15.0]);
        crate::markers::set(&b, &[10.0]);
        let out = super::montage(&ffmpeg, &[a, b], 23, |_| {}).unwrap();
        let (d, w, h) = super::mp4_info(&out).unwrap();
        // a: 2-7.5 and 12-16.5 (10 s); b: 7-11.5 (4.5 s).
        assert!((d - 14.5).abs() < 0.3, "{d}");
        assert_eq!((w, h), (1280, 720));
        assert!(super::has_audio(&ffmpeg, &out));
        let kills = crate::markers::of(&crate::markers::all(), &out).to_vec();
        assert_eq!(kills.len(), 4, "{kills:?}");
        assert!((kills[0] - 3.0).abs() < 0.01 && (kills[2] - 8.5).abs() < 0.01 && (kills[3] - 13.0).abs() < 0.01, "{kills:?}");
        assert_eq!(out.parent(), Some(dir.as_path()));
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }
}
