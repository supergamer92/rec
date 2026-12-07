//! The Clipr mark ("In and out", assets/logo/mark.svg): two corner brackets for a
//! clip's in and out points around a red square, the moment you pressed the key. A few
//! rectangles on a 16-unit grid, rasterized here at whatever size Windows wants,
//! so the tray and taskbar icons stay crisp with no image files to ship.

/// The "in" bracket (top-left), as (x, y, w, h) in grid units. The "out" bracket
/// is the same shape turned 180° about the centre. Keep in sync with mark.svg:
/// M2 3h5v2H4v3H2z, its mirror M9 11h3V8h2v5H9z, and the red M7 7h2v2H7z.
const IN: [(f32, f32, f32, f32); 2] = [(2.0, 3.0, 5.0, 2.0), (2.0, 5.0, 2.0, 3.0)];
const RED: [u8; 3] = [255, 69, 58];

pub type Px = (i64, i64, i64, i64); // x0, y0, x1, y1 (exclusive)

/// The mark's rectangles in whole pixels at `n` px (hinting): crisp at in-between
/// sizes too, e.g. 20 px for the tray at 125% scaling. The "out" bracket mirrors
/// the snapped "in" bracket so both always match, and the red square is centred
/// exactly (its size takes the parity of `n`).
pub fn shapes(n: u32) -> (Vec<Px>, Px) {
    let (n, k) = (n as i64, n as f32 / 16.0);
    let p = |v: f32| (v * k).round() as i64;
    let inn: Vec<Px> = IN.iter().map(|r| (p(r.0), p(r.1), p(r.0 + r.2), p(r.1 + r.3))).collect();
    let out = inn.iter().map(|&(x0, y0, x1, y1)| (n - x1, n - y1, n - x0, n - y0));
    // Nearest size to 2 units that can sit exactly centred (same parity as n);
    // on a tie take the bigger one so the dot never gets lost.
    let t = 2.0 * k;
    let mut lo = t.floor() as i64;
    if (n - lo) % 2 != 0 {
        lo -= 1;
    }
    let d = if t - (lo as f32) < (lo + 2) as f32 - t { lo } else { lo + 2 }.max(2);
    let o = (n - d) / 2;
    (inn.iter().copied().chain(out).collect(), (o, o, o + d, o + d))
}

/// `n`×`n` RGBA. `light` = drawn on a light surface (light taskbar): dark brackets.
pub fn rgba(n: u32, light: bool) -> Vec<u8> {
    tray(n, light, false, false)
}

/// The tray icon: the mark, all red while a recording runs (record mode), with a grey
/// square while the buffer is paused (no game running).
pub fn tray(n: u32, light: bool, recording: bool, paused: bool) -> Vec<u8> {
    let ink = if recording { RED } else if light { [28, 28, 30] } else { [239, 239, 239] };
    let fill = if paused && !recording { [128, 128, 134] } else { RED };
    let (brackets, dot) = shapes(n);
    let inside = |x: i64, y: i64, (x0, y0, x1, y1): Px| x >= x0 && x < x1 && y >= y0 && y < y1;
    let mut out = Vec::with_capacity((n * n * 4) as usize);
    for y in 0..n as i64 {
        for x in 0..n as i64 {
            let px = if inside(x, y, dot) {
                [fill[0], fill[1], fill[2], 255]
            } else if brackets.iter().any(|r| inside(x, y, *r)) {
                [ink[0], ink[1], ink[2], 255]
            } else {
                [0, 0, 0, 0]
            };
            out.extend_from_slice(&px);
        }
    }
    out
}

/// The watermark for a clip `video_h` lines tall: the mark (about 5% of the height,
/// a little see-through) on a soft shadow so it reads on bright scenes too. Returns
/// a PNG and how far (px) to keep the image from the right and bottom edges.
pub fn watermark(video_h: u32) -> (Vec<u8>, u32) {
    let n = ((video_h as f32 * 0.052).round() as u32).max(24) & !1;
    let pad = n / 6;
    let side = n + 2 * pad;
    let mark = rgba(n, false);
    let alpha = |x: i64, y: i64| -> f32 {
        let (mx, my) = (x - pad as i64, y - pad as i64);
        if mx < 0 || my < 0 || mx >= n as i64 || my >= n as i64 {
            return 0.0;
        }
        mark[((my as u32 * n + mx as u32) * 4 + 3) as usize] as f32 / 255.0
    };
    // Shadow: the mark's shape, blurred (two box passes) and nudged down a touch.
    let r = (n / 14).max(1) as i64;
    let drop = (n / 28) as i64;
    let s = side as i64;
    let mut sh: Vec<f32> = (0..s * s).map(|i| alpha(i % s, i / s - drop)).collect();
    for _ in 0..2 {
        let mut t = vec![0.0; sh.len()];
        for y in 0..s {
            for x in 0..s {
                let (mut sum, mut k) = (0.0, 0.0);
                for d in -r..=r {
                    if (0..s).contains(&(x + d)) {
                        sum += sh[(y * s + x + d) as usize];
                        k += 1.0;
                    }
                }
                t[(y * s + x) as usize] = sum / k;
            }
        }
        for y in 0..s {
            for x in 0..s {
                let (mut sum, mut k) = (0.0, 0.0);
                for d in -r..=r {
                    if (0..s).contains(&(y + d)) {
                        sum += t[((y + d) * s + x) as usize];
                        k += 1.0;
                    }
                }
                sh[(y * s + x) as usize] = sum / k;
            }
        }
    }
    const OPACITY: f32 = 0.85;
    const SHADOW: f32 = 0.55;
    let mut out = Vec::with_capacity((side * side * 4) as usize);
    for y in 0..s {
        for x in 0..s {
            let a = alpha(x, y);
            let (mx, my) = ((x - pad as i64).clamp(0, n as i64 - 1), (y - pad as i64).clamp(0, n as i64 - 1));
            let i = ((my as u32 * n + mx as u32) * 4) as usize;
            let (ma, sa) = (a * OPACITY, sh[(y * s + x) as usize] * SHADOW);
            // mark over shadow (black)
            let oa = ma + sa * (1.0 - ma);
            let px = if oa > 0.0 { [0, 1, 2].map(|c| (mark[i + c] as f32 * ma / oa).round() as u8) } else { [0, 0, 0] };
            out.extend_from_slice(&[px[0], px[1], px[2], (oa * 255.0).round() as u8]);
        }
    }
    let mut png_bytes = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut png_bytes, side, side);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        if let Ok(mut w) = enc.write_header() {
            let _ = w.write_image_data(&out);
        }
    }
    // The mark's ink starts 2/16 in from its box; keep the ink ~2.6% of the height
    // from the edges.
    let ink_gap = pad + n / 8;
    let margin = ((video_h as f32 * 0.026).round() as u32).saturating_sub(ink_gap);
    (png_bytes, margin)
}

#[cfg(test)]
mod tests {
    /// REC_WM_OUT=dir cargo test write_watermarks -- --ignored: the watermark PNGs.
    #[test]
    #[ignore]
    fn write_watermarks() {
        let dir = std::path::PathBuf::from(std::env::var("REC_WM_OUT").unwrap());
        for h in [720, 1080, 1440] {
            let (png, margin) = super::watermark(h);
            std::fs::write(dir.join(format!("wm{h}.png")), png).unwrap();
            println!("{h}: margin {margin}");
        }
    }

    #[test]
    fn brackets_match_at_every_size() {
        for n in [16u32, 20, 24, 30, 32, 40, 48, 64] {
            let (b, _) = super::shapes(n);
            let size = |r: &super::Px| (r.2 - r.0, r.3 - r.1);
            assert_eq!(size(&b[0]), size(&b[2]), "{n}");
            assert_eq!(size(&b[1]), size(&b[3]), "{n}");
            // Arms join: horizontal arm's bottom edge = vertical arm's top edge.
            assert_eq!(b[0].3, b[1].1, "{n}");
        }
    }

    #[test]
    fn crisp_at_every_size() {
        for n in [16u32, 20, 24, 32, 48, 64] {
            let px = super::rgba(n, false);
            // Every pixel is fully on or fully off.
            assert!(px.chunks(4).all(|p| p[3] == 0 || p[3] == 255), "{n}");
        }
        // Spot checks at 16: both corners, the red square, the gaps around it.
        let px = super::rgba(16, false);
        let at = |x: usize, y: usize| &px[(y * 16 + x) * 4..(y * 16 + x) * 4 + 4];
        assert_eq!(at(2, 3), &[239, 239, 239, 255]);
        assert_eq!(at(13, 12), &[239, 239, 239, 255]);
        assert_eq!(at(7, 7), &[255, 69, 58, 255]);
        assert_eq!(at(8, 8), &[255, 69, 58, 255]);
        assert_eq!(at(6, 6)[3], 0);
        assert_eq!(at(9, 9)[3], 0);
    }

    /// `CLIPR_DUMP_LOGO=<dir> cargo test dump_logo -- --ignored` writes raw RGBA
    /// renders for eyeballing (e.g. ffmpeg -f rawvideo -pix_fmt rgba -s 20x20).
    #[test]
    #[ignore]
    fn dump_logo() {
        let dir = std::path::PathBuf::from(std::env::var("CLIPR_DUMP_LOGO").expect("CLIPR_DUMP_LOGO"));
        for n in [16u32, 20, 24, 32, 64] {
            for light in [false, true] {
                std::fs::write(dir.join(format!("logo_{n}_{}.rgba", if light { "light" } else { "dark" })), super::rgba(n, light)).unwrap();
            }
        }
    }
}
