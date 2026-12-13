use super::*;
use std::io::Write;
use std::process::Stdio;

fn ffmpeg() -> Option<PathBuf> {
    crate::recorder::find_ffmpeg(&crate::config::Config::default()).ok()
}

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rec_engine_test_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

/// Colour bars go through the encoder and our MPEG-TS writer, ffmpeg decodes the
/// file, and the colours come back as they went in: the stream is valid H.264 in
/// a valid container, and the BGRA -> YUV conversion matches how it's labelled.
#[test]
fn encoded_chunk_decodes_to_the_same_colours() {
    use windows::Win32::Graphics::Direct3D11::ID3D11Resource;
    use windows::core::Interface;
    let Some(ffmpeg) = ffmpeg() else { return };
    if !supported() {
        return; // no NVIDIA encoder on this machine
    }
    let (w, h) = (640u32, 360u32);
    let (device, context) = capture::nvidia_device().unwrap();
    let mut enc = nvenc::Encoder::new(&device, w, h, 60, 18).unwrap();
    // Four bars, as B, G, R.
    let bars: [[u8; 3]; 4] = [[0, 0, 255], [0, 255, 0], [255, 0, 0], [128, 128, 128]];
    let mut pixels = Vec::with_capacity((w * h * 4) as usize);
    for _ in 0..h {
        for x in 0..w {
            let c = bars[(x * 4 / w) as usize];
            pixels.extend_from_slice(&[c[0], c[1], c[2], 255]);
        }
    }
    let resource: ID3D11Resource = enc.texture().cast().unwrap();
    unsafe { context.UpdateSubresource(&resource, 0, None, pixels.as_ptr().cast(), w * 4, 0) };

    let path = temp("bars.ts");
    let mut out = ts::Writer::new(std::fs::File::create(&path).unwrap(), 0);
    let mut data = Vec::new();
    for i in 0..30u64 {
        data.clear();
        let key = enc.encode(i == 0, &mut data).unwrap();
        assert_eq!(key, i == 0, "only the picture asked for is a keyframe");
        assert!(!data.is_empty());
        out.video(OFFSET + i * 1500, key, &data).unwrap();
    }
    out.finish().unwrap();

    // ffmpeg must read it without complaint, as 30 pictures...
    let probe = crate::recorder::ffmpeg_cmd(&ffmpeg)
        .args(["-hide_banner", "-v", "error", "-i"])
        .arg(&path)
        .args(["-f", "framemd5", "-"])
        .output()
        .unwrap();
    assert!(probe.stderr.is_empty(), "{}", String::from_utf8_lossy(&probe.stderr));
    let frames = String::from_utf8_lossy(&probe.stdout).lines().filter(|l| !l.starts_with('#')).count();
    assert_eq!(frames, 30);
    // ...and the last one has the bars' colours.
    let raw = crate::recorder::ffmpeg_cmd(&ffmpeg)
        .args(["-hide_banner", "-v", "error", "-i"])
        .arg(&path)
        .args(["-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
        .output()
        .unwrap();
    let size = (w * h * 3) as usize;
    assert_eq!(raw.stdout.len(), size * 30, "{}", String::from_utf8_lossy(&raw.stderr));
    let last = &raw.stdout[size * 29..];
    for (i, bar) in bars.iter().enumerate() {
        let x = (w as usize / 4) * i + w as usize / 8;
        let at = ((h as usize / 2) * w as usize + x) * 3;
        let rgb = &last[at..at + 3];
        for (got, want) in rgb.iter().zip([bar[2], bar[1], bar[0]]) {
            assert!((*got as i32 - want as i32).abs() <= 6, "bar {i}: got {rgb:?}, want (r, g, b) of {bar:?} reversed");
        }
    }
    let _ = std::fs::remove_file(&path);
}

/// A click fed to the AAC encoder comes out of a decoder `aac::DELAY` samples
/// later than it went in; the engine's timestamps take that off.
#[test]
fn aac_delay_is_what_the_timestamps_assume() {
    let Some(ffmpeg) = ffmpeg() else { return };
    init_com();
    let Ok(mut enc) = aac::Aac::new() else { return };
    let click_at = 24_000usize;
    let mut pcm = vec![0f32; 48_000 * 2];
    for i in 0..48 {
        pcm[(click_at + i) * 2] = 0.9;
        pcm[(click_at + i) * 2 + 1] = 0.9;
    }
    let path = temp("click.aac");
    let mut file = std::fs::File::create(&path).unwrap();
    let mut frames = 0;
    for part in pcm.chunks(960) {
        enc.encode(part, |f| {
            file.write_all(f).unwrap();
            frames += 1;
        })
        .unwrap();
    }
    drop(file);
    assert!(frames >= 40, "one frame per 1024 samples: got {frames}");
    let out = crate::recorder::ffmpeg_cmd(&ffmpeg)
        .args(["-hide_banner", "-v", "error", "-i"])
        .arg(&path)
        .args(["-f", "f32le", "-ac", "1", "-"])
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(out.stderr.is_empty(), "{}", String::from_utf8_lossy(&out.stderr));
    let samples: Vec<f32> = out.stdout.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
    let first_loud = samples.iter().position(|s| s.abs() > 0.3).expect("the click is in the decoded sound");
    let delay = first_loud as i64 - click_at as i64;
    println!("AAC delay: {delay} samples ({frames} frames in, {} samples out)", samples.len());
    assert!((delay - aac::DELAY as i64).abs() <= 64, "measured {delay}, assumed {}", aac::DELAY);
    let _ = std::fs::remove_file(&path);
}

/// The writer puts each sound frame in the chunk whose pictures it plays under,
/// and a cut starts a new file exactly at the picture that asked for it.
#[test]
fn chunks_split_at_the_cut_with_their_own_sound() {
    let dir = temp("chunks");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (tx, rx) = channel::<Msg>();
    let writer = {
        let dir = dir.clone();
        std::thread::spawn(move || write_chunks(rx, &dir, 7, 1, 60, 0, channel().0))
    };
    let now = SystemTime::now();
    // 120 pictures (2 s) with a new chunk at picture 60, and the sound for them
    // arriving late, as it does: all of it after all of the pictures.
    for slot in 0..120i64 {
        let new_chunk = slot == 0 || slot == 60;
        tx.send(Msg::Video { slot, new_chunk, wall: now, at: Instant::now(), data: vec![0, 0, 0, 1, 9, slot as u8] }).unwrap();
    }
    for index in 0..100u64 {
        tx.send(Msg::Audio { track: 0, index, start: 0, data: vec![0xFF, 0xF1, index as u8] }).unwrap();
    }
    drop(tx);
    writer.join().unwrap().unwrap();

    let count = |file: &str, pid: u16| {
        let data = std::fs::read(dir.join(file)).unwrap();
        assert_eq!(data.len() % 188, 0);
        // Packets that start a PES packet on this stream.
        data.chunks(188).filter(|p| (((p[1] & 0x1F) as u16) << 8 | p[2] as u16) == pid && p[1] & 0x40 != 0).count()
    };
    assert_eq!(count("seg_00000007.ts", 0x100), 60);
    assert_eq!(count("seg_00000008.ts", 0x100), 60);
    // One second of sound is 46.875 frames: 47 start within the first second.
    assert_eq!(count("seg_00000007.ts", 0x101), 47);
    // The second chunk gets the rest up to the last picture's end (2 s = 93.75).
    assert_eq!(count("seg_00000008.ts", 0x101), 94 - 47);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The clip saver reads where a chunk's pictures start straight from the file.
#[test]
fn a_chunks_first_timestamp_reads_back() {
    let path = temp("first.ts");
    let mut out = ts::Writer::new(std::fs::File::create(&path).unwrap(), 3);
    let start = OFFSET + 1500 * 7 + (1 << 32); // past 32 bits: all 33 are read
    out.audio(0, start - 300, &[0xFF, 0xF1, 0]).unwrap();
    out.video(start, true, &[0, 0, 0, 1, 9, 0xF0]).unwrap();
    out.video(start + 1500, false, &[0, 0, 0, 1, 9, 0xF0]).unwrap();
    out.finish().unwrap();
    assert_eq!(crate::buffer::first_video_pts(&path), Some(start));
    let _ = std::fs::remove_file(&path);
}

/// The pop-up's picture: a BMP, each pixel the average of the screen pixels it
/// covers, stored bottom row first with rows padded to four bytes.
#[test]
fn the_pop_ups_picture_is_a_small_bmp() {
    let px = |b: u8, g: u8, r: u8| [b, g, r, 255];
    let top = [px(10, 20, 30), px(30, 40, 50), px(200, 0, 0), px(100, 0, 0)].concat();
    let bottom = [px(10, 20, 30), px(30, 40, 50), px(0, 0, 0), px(100, 0, 8)].concat();
    // 4x2 down to 2x1: one row of two pixels (six bytes, padded to eight).
    let bmp = tap::small_bmp(&[&top[..], &bottom[..]].concat(), 4, 2, 2);
    assert_eq!(bmp.len(), 54 + 8);
    assert_eq!(&bmp[..2], b"BM");
    assert_eq!(u32::from_le_bytes(bmp[2..6].try_into().unwrap()), 62);
    assert_eq!(u32::from_le_bytes(bmp[10..14].try_into().unwrap()), 54);
    assert_eq!((i32::from_le_bytes(bmp[18..22].try_into().unwrap()), i32::from_le_bytes(bmp[22..26].try_into().unwrap())), (2, 1));
    assert_eq!(&bmp[54..], &[20, 30, 40, 100, 0, 2, 0, 0]);
    // Same size: the rows swap places, the pixels stay as they are.
    let bmp = tap::small_bmp(&[&top[..8], &bottom[8..]].concat(), 2, 2, 2);
    assert_eq!(&bmp[54..], &[0, 0, 0, 100, 0, 8, 0, 0, 10, 20, 30, 30, 40, 50, 0, 0]);
}

/// Shrinking a patch of screen for the kill detector averages what each new pixel
/// covers, whole pixels and part pixels alike.
#[test]
fn shrinking_averages_the_pixels_covered() {
    // 4x4 -> 2x2: each new pixel is the mean of a 2x2 block. (B, G, R, A in; R, G, B out.)
    let mut px = Vec::new();
    for y in 0..4u8 {
        for x in 0..4u8 {
            px.extend_from_slice(&[x * 10, y * 20, 200 + x + y, 255]);
        }
    }
    let out = tap::shrink_to_rgb(&px, 4, 4, 2);
    // Top-left block: x 0..2, y 0..2 -> B 5, G 10, R 201.
    assert_eq!(&out[..3], &[201, 10, 5]);
    // Bottom-right block: x 2..4, y 2..4 -> B 25, G 50, R 205.
    assert_eq!(&out[9..], &[205, 50, 25]);

    // 3 wide -> 2: each new pixel covers one and a half old ones.
    let row: Vec<u8> = [[0u8, 0, 0, 255], [90, 90, 90, 255], [240, 240, 240, 255]].concat();
    let px: Vec<u8> = row.iter().copied().cycle().take(3 * 3 * 4).collect();
    let out = tap::shrink_to_rgb(&px, 3, 3, 2);
    assert_eq!(out[0], 30, "(0 + 90/2) / 1.5");
    assert_eq!(out[3], 190, "(90/2 + 240) / 1.5");

    // A flat colour stays that colour at any size.
    let flat: Vec<u8> = [10u8, 20, 30, 255].iter().copied().cycle().take(144 * 144 * 4).collect();
    assert!(tap::shrink_to_rgb(&flat, 144, 144, 64).chunks(3).all(|p| p == [30, 20, 10]));
}

/// The kill detector's verdicts on real footage don't depend on who shrank the
/// pictures: ffmpeg (as the detector has always had them) or `shrink_to_rgb` (as
/// it gets them from the engine). Run on a clip with kills in it:
/// `REC_TEST_CLIP=<video> cargo test detector_sees_the_same -- --ignored --nocapture`
#[test]
#[ignore]
fn detector_sees_the_same_either_way() {
    use std::io::Read;
    let Some(ffmpeg) = ffmpeg() else { return };
    let Some(clip) = std::env::var_os("REC_TEST_CLIP") else { return };
    let size = crate::buffer::video_size(&ffmpeg, Path::new(&clip)).expect("the clip's size");
    let (w, h) = (size.0 as i32, size.1 as i32);
    // The crosshair square, as `autoclip::focused_game` places it.
    let side = ((h as f32 * 0.10) as i32 / 2 * 2).max(64);
    let (x, y) = ((w - side) / 2, (h - side) / 2);
    let read = |filter: String, frame: usize| -> Vec<Vec<u8>> {
        let mut child = crate::recorder::ffmpeg_cmd(&ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-i"])
            .arg(&clip)
            .args(["-vf", &filter, "-f", "rawvideo", "-"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = child.stdout.take().unwrap();
        let mut frames = Vec::new();
        let mut buf = vec![0u8; frame];
        while out.read_exact(&mut buf).is_ok() {
            frames.push(buf.clone());
        }
        let _ = child.wait();
        frames
    };
    let crop = format!("fps=30,crop={side}:{side}:{x}:{y},format=bgra");
    let theirs = read(format!("{crop},scale=64:64:flags=area,format=rgb24"), 64 * 64 * 3);
    let raw = read(crop, (side * side * 4) as usize);
    assert_eq!(theirs.len(), raw.len());
    let (mut hits, mut differ, mut worst) = ((0, 0), 0, 0i32);
    let mut lines = (String::new(), String::new());
    for (a, bgra) in theirs.iter().zip(&raw) {
        let b = tap::shrink_to_rgb(bgra, side as usize, side as usize, 64);
        worst = worst.max(a.iter().zip(&b).map(|(p, q)| (*p as i32 - *q as i32).abs()).max().unwrap_or(0));
        let (ha, hb) = (crate::autoclip::is_marker(a), crate::autoclip::is_marker(&b));
        hits = (hits.0 + ha as u32, hits.1 + hb as u32);
        differ += (ha != hb) as u32;
        lines.0.push(if ha { '#' } else { '.' });
        lines.1.push(if hb { '#' } else { '.' });
    }
    println!("{} frames; marker seen in {} (ffmpeg) and {} (engine); verdicts differ on {differ}; largest pixel difference {worst}", raw.len(), hits.0, hits.1);
    for (a, b) in lines.0.as_bytes().chunks(150).zip(lines.1.as_bytes().chunks(150)) {
        println!("  ffmpeg {}\n  engine {}", String::from_utf8_lossy(a), String::from_utf8_lossy(b));
    }
    // Flashes (runs of marker frames) must start within a frame of each other.
    let starts = |s: &str| -> Vec<usize> { s.char_indices().filter(|&(i, c)| c == '#' && (i == 0 || s.as_bytes()[i - 1] != b'#')).map(|(i, _)| i).collect() };
    let (fa, fb) = (starts(&lines.0), starts(&lines.1));
    assert_eq!(fa.len(), fb.len(), "flashes: {fa:?} vs {fb:?}");
    assert!(fa.iter().zip(&fb).all(|(a, b)| a.abs_diff(*b) <= 1), "flashes: {fa:?} vs {fb:?}");
}

/// Frames from the screen go to the slots of a steady beat: one each, the first
/// to come for a slot; and where a slot got none, the next frame fills it rather
/// than a copy of the old picture.
#[test]
fn frames_find_their_slots() {
    // Runs frames (the slot nearest each one's time) through `place`; returns the
    // slot each got, and how many slots were left to repeat the picture before.
    let run = |stamps: &[i64]| -> (Vec<Option<i64>>, i64) {
        let (mut last, mut repeats) = (-1, 0);
        let placed = stamps
            .iter()
            .map(|&s| {
                let slot = place(s, last, false);
                if let Some(slot) = slot {
                    repeats += if last >= 0 { slot - last - 1 } else { 0 };
                    last = slot;
                }
                slot
            })
            .collect();
        (placed, repeats)
    };
    // A 144 Hz screen at 60: two or three frames per slot, the first one used.
    assert_eq!(run(&[0, 0, 0, 1, 1, 2, 2, 2]), (vec![Some(0), None, None, Some(1), None, Some(2), None, None], 0));
    // The game skips a beat (nothing for slot 1), then two frames come for slot 2:
    // the first fills the gap, the second takes its own slot. No copy needed.
    assert_eq!(run(&[0, 0, 2, 2, 3]), (vec![Some(0), None, Some(1), Some(2), Some(3)], 0));
    // Nothing for slots 1 to 3 (a still moment): two copies, then the new frame a
    // slot early, and the ones after it follow on (each a slot early, until a slot
    // gets two frames: never more than one slot, a 60th of a second).
    assert_eq!(run(&[0, 4, 5, 6]), (vec![Some(0), Some(3), Some(4), Some(5)], 2));
    assert_eq!(run(&[0, 4, 5, 5, 6]), (vec![Some(0), Some(3), Some(4), Some(5), Some(6)], 2));
    // A screen slower than the recording (45 a second): every frame used once.
    assert_eq!(run(&[0, 1, 3, 4, 5, 7, 8]).0, vec![Some(0), Some(1), Some(2), Some(3), Some(4), Some(6), Some(7)]);
    // A frame that reaches us after its slot was filled with a copy takes the next.
    assert_eq!(place(5, 5, true), Some(6));
    assert_eq!(place(4, 5, true), Some(6));
    assert_eq!(place(5, 5, false), None);
}
