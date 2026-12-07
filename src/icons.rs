//! Game icons for the library sidebar: pulled once from the game's exe when you clip
//! it and cached as a PNG. Games without one (or "Desktop") show their first letter.

use std::path::{Path, PathBuf};

const SIZE: i32 = 64;

pub fn dir() -> PathBuf {
    crate::config::cache_dir().join("icons")
}

pub fn path(game: &str) -> PathBuf {
    dir().join(format!("{game}.png"))
}

/// Caches `exe`'s icon for `game` unless it's already there. Cheap when it is (one stat).
pub fn ensure(game: &str, exe: &str) {
    let out = path(game);
    if out.exists() || game.is_empty() {
        return;
    }
    let Some(rgba) = extract(exe, SIZE) else {
        crate::log!("no icon in {exe}");
        return;
    };
    if let Err(e) = write_png(&out, &rgba, SIZE as u32) {
        crate::log!("couldn't save icon for {game}: {e:#}");
    }
}

fn write_png(out: &Path, rgba: &[u8], size: u32) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir())?;
    let tmp = out.with_extension("png.tmp");
    {
        let w = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
        let mut enc = png::Encoder::new(w, size, size);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header()?.write_image_data(rgba)?;
    }
    std::fs::rename(&tmp, out)?;
    Ok(())
}

/// The exe's main icon at `size`×`size` as straight RGBA, or None if it has none.
fn extract(exe: &str, size: i32) -> Option<Vec<u8>> {
    use windows_sys::Win32::Graphics::Gdi::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO, PrivateExtractIconsW};
    unsafe {
        let wexe: Vec<u16> = exe.encode_utf16().chain(Some(0)).collect();
        let mut hicon: HICON = std::ptr::null_mut();
        let mut id = 0u32;
        let n = PrivateExtractIconsW(wexe.as_ptr(), 0, size, size, &mut hicon, &mut id, 1, 0);
        if n == 0 || n == u32::MAX || hicon.is_null() {
            return None;
        }
        let mut ii: ICONINFO = std::mem::zeroed();
        let ok = GetIconInfo(hicon, &mut ii) != 0;
        let result = (|| {
            if !ok || ii.hbmColor.is_null() {
                return None;
            }
            let dc = CreateCompatibleDC(std::ptr::null_mut());
            let read = |bmp: HBITMAP| {
                let mut bmi: BITMAPINFO = std::mem::zeroed();
                bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
                bmi.bmiHeader.biWidth = size;
                bmi.bmiHeader.biHeight = -size; // top-down
                bmi.bmiHeader.biPlanes = 1;
                bmi.bmiHeader.biBitCount = 32;
                bmi.bmiHeader.biCompression = BI_RGB;
                let mut buf = vec![0u8; (size * size * 4) as usize];
                let lines = GetDIBits(dc, bmp, 0, size as u32, buf.as_mut_ptr() as *mut _, &mut bmi, DIB_RGB_COLORS);
                (lines == size).then_some(buf)
            };
            let color = read(ii.hbmColor);
            // Old-style icons have no alpha channel: take transparency from the mask.
            let out = color.map(|mut px| {
                if px.chunks_exact(4).all(|p| p[3] == 0) {
                    if let Some(mask) = (!ii.hbmMask.is_null()).then(|| read(ii.hbmMask)).flatten() {
                        for (p, m) in px.chunks_exact_mut(4).zip(mask.chunks_exact(4)) {
                            p[3] = if m[0] == 0 { 255 } else { 0 };
                        }
                    }
                }
                for p in px.chunks_exact_mut(4) {
                    p.swap(0, 2); // BGRA -> RGBA
                }
                px
            });
            DeleteDC(dc);
            out.filter(|px| px.chunks_exact(4).any(|p| p[3] > 0))
        })();
        if !ii.hbmColor.is_null() {
            DeleteObject(ii.hbmColor);
        }
        if !ii.hbmMask.is_null() {
            DeleteObject(ii.hbmMask);
        }
        DestroyIcon(hicon);
        result
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn extracts_an_exe_icon() {
        let exe = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into()) + r"\explorer.exe";
        let px = super::extract(&exe, super::SIZE).expect("explorer.exe has an icon");
        assert_eq!(px.len(), (super::SIZE * super::SIZE * 4) as usize);
        assert!(px.chunks_exact(4).any(|p| p[3] == 255));
        assert!(px.chunks_exact(4).any(|p| p[3] == 0), "corners should be transparent");
    }
}
