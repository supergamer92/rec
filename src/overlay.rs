//! The "Clip saved" pop-up. A plain Win32 layered window painted with GDI:
//! topmost, click-through, never takes focus, and excluded from screen capture so
//! it never shows up in your clips. Its animation timer only runs while it's on
//! screen; the rest of the time it costs nothing.

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Instant;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const WM_SHOW_TOAST: u32 = WM_APP + 1;
const TIMER_ANIM: usize = 1;
const FRAME_MS: u32 = 15;
const ENTER_MS: f32 = 200.0;
const EXIT_MS: f32 = 260.0;
const MAX_ALPHA: f32 = 248.0;

// Layout in 96-DPI pixels.
const W: f32 = 400.0;
const H: f32 = 86.0;
const MARGIN: f32 = 24.0;
const SLIDE: f32 = 24.0;
const MEDIA_W: f32 = 108.0;
const MEDIA_H: f32 = 61.0;

pub(crate) type Rgb = (u8, u8, u8);

// Same materials as the library window: a near-black lit plate with a faint red light
// in the top-left corner, hairline edges and white text at three strengths.
pub(crate) const PLATE_TL: Rgb = (27, 16, 18);
pub(crate) const PLATE_TR: Rgb = (19, 19, 21);
pub(crate) const PLATE_BL: Rgb = (12, 11, 12);
pub(crate) const PLATE_BR: Rgb = (9, 9, 10);
pub(crate) const EDGE: Rgb = (32, 32, 35);
pub(crate) const EDGE_LIT: Rgb = (44, 42, 45);
pub(crate) const TEXT: Rgb = (236, 236, 238);
pub(crate) const LABEL_2: Rgb = (148, 148, 156);
const TRACK: Rgb = (22, 21, 23);
pub(crate) const INK: Rgb = (239, 239, 239);
pub(crate) const REC: Rgb = (255, 69, 58);

#[derive(Clone, Copy, PartialEq)]
pub enum Tone {
    Busy,
    Success,
    Error,
}

impl Tone {
    /// The little status square's colour (as in the library: recording red, good, bad).
    fn color(self) -> Rgb {
        match self {
            Tone::Busy => REC,
            Tone::Success => (95, 191, 143),
            Tone::Error => (224, 112, 107),
        }
    }
    fn duration_ms(self) -> f32 {
        match self {
            Tone::Busy => 15_000.0, // replaced by the result long before this
            Tone::Success => 3_500.0,
            Tone::Error => 6_000.0,
        }
    }
}

struct Toast {
    tone: Tone,
    title: String,
    detail: String,
    image: Option<PathBuf>,
}

struct Anim {
    /// When this toast's countdown started.
    shown: Instant,
    /// When the window appeared. Kept across replacements so "Saving" -> "Clip
    /// saved" swaps in place instead of animating in again.
    entered: Instant,
}

static CURRENT: Mutex<Option<Toast>> = Mutex::new(None);
static ANIM: Mutex<Option<Anim>> = Mutex::new(None);
/// Loaded thumbnail (HBITMAP), owned by the UI thread.
static BITMAP: Mutex<isize> = Mutex::new(0);

/// Handle to the overlay window (stored as an integer so it can cross threads).
#[derive(Clone, Copy)]
pub struct Overlay(isize);

pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

pub(crate) const fn rgb((r, g, b): Rgb) -> u32 {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

pub(crate) fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t) as u8;
    (l(a.0, b.0), l(a.1, b.1), l(a.2, b.2))
}

pub(crate) fn ease_out(p: f32) -> f32 {
    1.0 - (1.0 - p.clamp(0.0, 1.0)).powi(3)
}

pub fn create() -> Overlay {
    unsafe {
        let class = wide("CliprOverlay");
        let hinst = GetModuleHandleW(std::ptr::null());
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.style = CS_DROPSHADOW;
        wc.lpfnWndProc = Some(wndproc);
        wc.hInstance = hinst;
        wc.lpszClassName = class.as_ptr();
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
            class.as_ptr(),
            class.as_ptr(),
            WS_POPUP,
            0,
            0,
            1,
            1,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        );
        SetLayeredWindowAttributes(hwnd, 0, 0, LWA_ALPHA);
        // Visible to you, invisible to screen capture: the pop-up never ends up in clips.
        // (Debug builds can set CLIPR_OVERLAY_CAPTURABLE=1 to screenshot it.)
        if !(cfg!(debug_assertions) && std::env::var_os("CLIPR_OVERLAY_CAPTURABLE").is_some()) {
            SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        }
        Overlay(hwnd as isize)
    }
}

impl Overlay {
    /// Safe to call from any thread. `image` is a BMP shown as the thumbnail.
    pub fn show(&self, tone: Tone, title: &str, detail: &str, image: Option<PathBuf>) {
        *CURRENT.lock().unwrap() = Some(Toast { tone, title: title.into(), detail: detail.into(), image });
        unsafe {
            PostMessageW(self.0 as HWND, WM_SHOW_TOAST, 0, 0);
        }
    }
}

/// Window geometry in physical pixels: (final x, y, w, h, scale).
unsafe fn geometry(hwnd: HWND) -> (i32, i32, i32, i32, f32) {
    unsafe {
        let s = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
        let mut work: RECT = std::mem::zeroed();
        SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut work as *mut _ as *mut _, 0);
        let (w, h) = ((W * s) as i32, (H * s) as i32);
        (work.right - w - (MARGIN * s) as i32, work.top + (MARGIN * s) as i32, w, h, s)
    }
}

unsafe fn load_image(path: Option<&PathBuf>) {
    unsafe {
        let mut slot = BITMAP.lock().unwrap();
        if *slot != 0 {
            DeleteObject(*slot as HGDIOBJ);
            *slot = 0;
        }
        if let Some(p) = path {
            let w = wide(&p.to_string_lossy());
            let h = LoadImageW(std::ptr::null_mut(), w.as_ptr(), IMAGE_BITMAP, 0, 0, LR_LOADFROMFILE | LR_CREATEDIBSECTION);
            *slot = h as isize;
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_SHOW_TOAST => {
                let image = CURRENT.lock().unwrap().as_ref().and_then(|t| t.image.clone());
                load_image(image.as_ref());
                let now = Instant::now();
                let mut anim = ANIM.lock().unwrap();
                let entered = anim.as_ref().map_or(now, |a| a.entered);
                *anim = Some(Anim { shown: now, entered });
                drop(anim);
                let (x, y, w, h, s) = geometry(hwnd);
                let start_x = if entered == now { x + (SLIDE * s) as i32 } else { x };
                SetWindowPos(hwnd, HWND_TOPMOST, start_x, y, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
                InvalidateRect(hwnd, std::ptr::null(), 0);
                SetTimer(hwnd, TIMER_ANIM, FRAME_MS, None);
                tick(hwnd);
                0
            }
            WM_TIMER if wp == TIMER_ANIM => {
                tick(hwnd);
                0
            }
            WM_ERASEBKGND => 1, // we paint every pixel ourselves (no flicker)
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let hdc = BeginPaint(hwnd, &mut ps);
                paint(hwnd, hdc);
                EndPaint(hwnd, &ps);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

/// One animation frame: slide + fade in, countdown bar, fade out, then hide.
unsafe fn tick(hwnd: HWND) {
    unsafe {
        let Some(tone) = CURRENT.lock().unwrap().as_ref().map(|t| t.tone) else { return };
        let (shown, entered) = match ANIM.lock().unwrap().as_ref() {
            Some(a) => (a.shown, a.entered),
            None => return,
        };
        let since_enter = entered.elapsed().as_secs_f32() * 1000.0;
        let remaining = tone.duration_ms() - shown.elapsed().as_secs_f32() * 1000.0;

        if remaining <= 0.0 {
            KillTimer(hwnd, TIMER_ANIM);
            ShowWindow(hwnd, SW_HIDE);
            SetLayeredWindowAttributes(hwnd, 0, 0, LWA_ALPHA);
            *ANIM.lock().unwrap() = None;
            load_image(None);
            return;
        }

        let enter = ease_out(since_enter / ENTER_MS);
        let exit = (remaining / EXIT_MS).clamp(0.0, 1.0);
        SetLayeredWindowAttributes(hwnd, 0, (MAX_ALPHA * enter.min(exit)) as u8, LWA_ALPHA);

        if since_enter < ENTER_MS + FRAME_MS as f32 {
            let (x, y, _, _, s) = geometry(hwnd);
            let dx = ((1.0 - enter) * SLIDE * s) as i32;
            SetWindowPos(hwnd, std::ptr::null_mut(), x + dx, y, 0, 0, SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER);
        }
        InvalidateRect(hwnd, std::ptr::null(), 0); // the progress line moves every frame
    }
}

unsafe fn paint(hwnd: HWND, hdc: HDC) {
    unsafe {
        let guard = CURRENT.lock().unwrap();
        let Some(t) = guard.as_ref() else { return };
        let elapsed = ANIM.lock().unwrap().as_ref().map_or(0.0, |a| a.shown.elapsed().as_secs_f32());
        let s = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
        let mut rc: RECT = std::mem::zeroed();
        GetClientRect(hwnd, &mut rc);
        let (w, h) = (rc.right, rc.bottom);

        // Draw offscreen and blit once: no flicker while animating.
        let mem = CreateCompatibleDC(hdc);
        let bmp = CreateCompatibleBitmap(hdc, w, h);
        let old_bmp = SelectObject(mem, bmp);
        draw(mem, w, h, s, t, elapsed, *BITMAP.lock().unwrap() as HBITMAP);
        BitBlt(hdc, 0, 0, w, h, mem, 0, 0, SRCCOPY);
        SelectObject(mem, old_bmp);
        DeleteObject(bmp);
        DeleteDC(mem);
    }
}

/// Paints the whole toast into `mem` (w x h pixels at DPI scale `s`).
unsafe fn draw(mem: HDC, w: i32, h: i32, s: f32, t: &Toast, elapsed: f32, thumb: HBITMAP) {
    unsafe {
        let progress = (elapsed * 1000.0 / t.tone.duration_ms()).clamp(0.0, 1.0);
        let px = |v: f32| (v * s).round() as i32;
        let one = px(1.0).max(1);
        let base = mix(PLATE_BL, PLATE_BR, 0.5);
        // Saving: the red square breathes, like the recording dot.
        let pulse = if t.tone == Tone::Busy { 0.35 + 0.65 * (0.5 + 0.5 * (elapsed * 4.5).cos()) } else { 1.0 };
        let status = mix(base, t.tone.color(), pulse);

        // Plate: lit from the top left, hairline frame with a brighter top edge.
        gradient_quad(mem, 0, 0, w, h, PLATE_TL, PLATE_TR, PLATE_BL, PLATE_BR);
        fill(mem, 0, 0, w, one, EDGE);
        fill(mem, 0, h - one, w, h, EDGE);
        fill(mem, 0, 0, one, h, EDGE);
        fill(mem, w - one, 0, w, h, EDGE);
        gradient_h(mem, one, 0, w - one, one, EDGE_LIT, EDGE);

        // Media: the clip's thumbnail, or a small lit tile with the Rec mark.
        let (mw, mh) = (px(MEDIA_W), px(MEDIA_H));
        let (mx, my) = (px(12.0), (h - mh) / 2);
        if !thumb.is_null() {
            draw_cover(mem, thumb, mx, my, mw, mh);
        } else {
            gradient_v(mem, mx, my, mx + mw, my + mh, (25, 24, 27), (14, 14, 16));
            let n = px(32.0) & !1;
            let (ox, oy) = (mx as i64 + (mw - n) as i64 / 2, my as i64 + (mh - n) as i64 / 2);
            let (brackets, dot) = crate::logo::shapes(n as u32);
            let rect = |(x0, y0, x1, y1): crate::logo::Px, c: Rgb| {
                fill(mem, (ox + x0) as i32, (oy + y0) as i32, (ox + x1) as i32, (oy + y1) as i32, c)
            };
            for r in brackets {
                rect(r, if t.tone == Tone::Error { mix(INK, base, 0.45) } else { INK });
            }
            rect(dot, mix(base, REC, pulse));
        }
        // Hairline around the media, lit along the top like the cards.
        let (mr, mb) = (mx + mw, my + mh);
        fill(mem, mx, my, mr, my + one, (52, 51, 55));
        fill(mem, mx, mb - one, mr, mb, (26, 26, 29));
        fill(mem, mx, my, mx + one, mb, (34, 34, 37));
        fill(mem, mr - one, my, mr, mb, (34, 34, 37));

        // Text: title, then a status square and the detail.
        let tx = mx + mw + px(16.0);
        let right = w - px(16.0);
        let flags = DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX;
        SetBkMode(mem, TRANSPARENT as i32);

        let title_font = make_font(px(15.0), 600, "Segoe UI Variable Display");
        let old_font = SelectObject(mem, title_font);
        SetTextColor(mem, rgb(TEXT));
        let title = wide(&t.title);
        let mut r1 = RECT { left: tx, top: px(22.0), right, bottom: px(44.0) };
        DrawTextW(mem, title.as_ptr(), -1, &mut r1, flags);

        let sq = px(6.0).max(4);
        let line_mid = px(55.0);
        fill(mem, tx, line_mid - sq / 2, tx + sq, line_mid - sq / 2 + sq, status);

        let detail_font = make_font(px(12.5), 400, "Segoe UI Variable Text");
        SelectObject(mem, detail_font);
        SetTextColor(mem, rgb(LABEL_2));
        let detail = wide(&t.detail);
        let mut r2 = RECT { left: tx + sq + px(8.0), top: px(46.0), right, bottom: px(64.0) };
        DrawTextW(mem, detail.as_ptr(), -1, &mut r2, flags | DT_VCENTER);

        // 1px line along the bottom: a red sweep while saving, then a quiet countdown.
        let (l0, l1) = (h - one * 2, h - one);
        fill(mem, one, l0, w - one, l1, TRACK);
        if t.tone == Tone::Busy {
            let seg = w / 4;
            let x0 = ((w + seg) as f32 * ease_out((elapsed * 0.8).fract())) as i32 - seg;
            gradient_h(mem, x0.max(one), l0, (x0 + seg).min(w - one), l1, TRACK, mix(TRACK, REC, 0.8));
        } else {
            let bw = ((1.0 - progress) * (w - 2 * one) as f32) as i32;
            gradient_h(mem, one, l0, one + bw, l1, (70, 70, 76), (150, 150, 158));
        }

        SelectObject(mem, old_font);
        DeleteObject(title_font);
        DeleteObject(detail_font);
    }
}

/// Draws `bmp` filling the box (centre-cropped), with high-quality downscaling.
unsafe fn draw_cover(dst: HDC, bmp: HBITMAP, x: i32, y: i32, w: i32, h: i32) {
    unsafe {
        let mut info: BITMAP = std::mem::zeroed();
        if GetObjectW(bmp as HGDIOBJ, std::mem::size_of::<BITMAP>() as i32, &mut info as *mut _ as *mut _) == 0 {
            return;
        }
        let (bw, bh) = (info.bmWidth, info.bmHeight.abs());
        if bw == 0 || bh == 0 {
            return;
        }
        let (mut sx, mut sy, mut sw, mut sh) = (0, 0, bw, bh);
        if bw * h > bh * w {
            sw = bh * w / h;
            sx = (bw - sw) / 2;
        } else {
            sh = bw * h / w;
            sy = (bh - sh) / 2;
        }
        let src = CreateCompatibleDC(dst);
        let old = SelectObject(src, bmp as HGDIOBJ);
        SetStretchBltMode(dst, HALFTONE);
        SetBrushOrgEx(dst, 0, 0, std::ptr::null_mut());
        StretchBlt(dst, x, y, w, h, src, sx, sy, sw, sh, SRCCOPY);
        SelectObject(src, old);
        DeleteDC(src);
    }
}

pub(crate) unsafe fn make_font(height: i32, weight: i32, face: &str) -> HFONT {
    let face = wide(face);
    unsafe {
        CreateFontW(-height, 0, 0, 0, weight, 0, 0, 0, DEFAULT_CHARSET as u32, OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32, CLEARTYPE_QUALITY as u32, DEFAULT_PITCH as u32, face.as_ptr())
    }
}

pub(crate) unsafe fn fill(hdc: HDC, l: i32, t: i32, r: i32, b: i32, c: Rgb) {
    unsafe {
        let brush = CreateSolidBrush(rgb(c));
        FillRect(hdc, &RECT { left: l, top: t, right: r, bottom: b }, brush);
        DeleteObject(brush);
    }
}

fn vertex(x: i32, y: i32, c: Rgb) -> TRIVERTEX {
    TRIVERTEX { x, y, Red: (c.0 as u16) << 8, Green: (c.1 as u16) << 8, Blue: (c.2 as u16) << 8, Alpha: 0xFF00 }
}

unsafe fn gradient_rect(hdc: HDC, l: i32, t: i32, r: i32, b: i32, from: Rgb, to: Rgb, mode: u32) {
    if r <= l || b <= t {
        return;
    }
    let verts = [vertex(l, t, from), vertex(r, b, to)];
    let rect = GRADIENT_RECT { UpperLeft: 0, LowerRight: 1 };
    unsafe {
        GradientFill(hdc, verts.as_ptr(), 2, &rect as *const _ as *const _, 1, mode);
    }
}

pub(crate) unsafe fn gradient_h(hdc: HDC, l: i32, t: i32, r: i32, b: i32, from: Rgb, to: Rgb) {
    unsafe { gradient_rect(hdc, l, t, r, b, from, to, GRADIENT_FILL_RECT_H) }
}

pub(crate) unsafe fn gradient_v(hdc: HDC, l: i32, t: i32, r: i32, b: i32, from: Rgb, to: Rgb) {
    unsafe { gradient_rect(hdc, l, t, r, b, from, to, GRADIENT_FILL_RECT_V) }
}

/// A different colour at each corner (two shaded triangles).
pub(crate) unsafe fn gradient_quad(hdc: HDC, l: i32, t: i32, r: i32, b: i32, tl: Rgb, tr: Rgb, bl: Rgb, br: Rgb) {
    let verts = [vertex(l, t, tl), vertex(r, t, tr), vertex(l, b, bl), vertex(r, b, br)];
    let tris = [GRADIENT_TRIANGLE { Vertex1: 0, Vertex2: 1, Vertex3: 2 }, GRADIENT_TRIANGLE { Vertex1: 1, Vertex2: 3, Vertex3: 2 }];
    unsafe {
        GradientFill(hdc, verts.as_ptr(), 4, tris.as_ptr() as *const _, 2, GRADIENT_FILL_TRIANGLE);
    }
}

/// Debug builds: `clipr.exe --render-toasts <dir> [thumb.bmp]` draws each pop-up
/// state into BMP files, to check the design without showing anything on screen.
#[cfg(debug_assertions)]
pub fn render_to_files(dir: &std::path::Path, image: Option<PathBuf>, scale: f32) {
    unsafe {
        let (w, h) = ((W * scale) as i32, (H * scale) as i32);
        let screen = GetDC(std::ptr::null_mut());
        let thumb: HBITMAP = match &image {
            Some(p) => {
                let wp = wide(&p.to_string_lossy());
                LoadImageW(std::ptr::null_mut(), wp.as_ptr(), IMAGE_BITMAP, 0, 0, LR_LOADFROMFILE | LR_CREATEDIBSECTION) as HBITMAP
            }
            None => std::ptr::null_mut(),
        };
        let cases = [
            (Tone::Busy, "Rainbow Six", "Saving the last 30s", 0.55, false),
            (Tone::Success, "Rainbow Six", "Saved · 30s · 24.1 MB", 1.4, true),
            (Tone::Success, "Rainbow Six", "Saved · 2 kills · 18.3 MB", 1.0, false),
            (Tone::Error, "Couldn't save clip", "Recording isn't running yet", 0.8, false),
        ];
        for (i, (tone, title, detail, elapsed, with_img)) in cases.into_iter().enumerate() {
            let mem = CreateCompatibleDC(screen);
            let bmp = CreateCompatibleBitmap(screen, w, h);
            let old = SelectObject(mem, bmp);
            let t = Toast { tone, title: title.into(), detail: detail.into(), image: None };
            draw(mem, w, h, scale, &t, elapsed, if with_img { thumb } else { std::ptr::null_mut() });
            SelectObject(mem, old);
            save_bmp(mem, bmp, w, h, &dir.join(format!("toast_{i}.bmp")));
            DeleteObject(bmp);
            DeleteDC(mem);
        }
        ReleaseDC(std::ptr::null_mut(), screen);
    }
}

/// Debug builds: writes what's drawn in `bmp` (selected out of `dc`) to a .bmp file.
#[cfg(debug_assertions)]
pub(crate) unsafe fn save_bmp(dc: HDC, bmp: HBITMAP, w: i32, h: i32, path: &std::path::Path) {
    unsafe {
        let mut bi: BITMAPINFO = std::mem::zeroed();
        bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bi.bmiHeader.biWidth = w;
        bi.bmiHeader.biHeight = -h;
        bi.bmiHeader.biPlanes = 1;
        bi.bmiHeader.biBitCount = 32;
        let mut px = vec![0u8; (w * h * 4) as usize];
        GetDIBits(dc, bmp, 0, h as u32, px.as_mut_ptr() as *mut _, &mut bi, DIB_RGB_COLORS);
        px.chunks_exact_mut(4).for_each(|p| p[3] = 255); // GDI leaves alpha at 0
        let mut file = Vec::new();
        file.extend_from_slice(b"BM");
        file.extend_from_slice(&(54 + px.len() as u32).to_le_bytes());
        file.extend_from_slice(&0u32.to_le_bytes());
        file.extend_from_slice(&54u32.to_le_bytes());
        for v in [40u32, w as u32, (-h) as u32] {
            file.extend_from_slice(&v.to_le_bytes());
        }
        file.extend_from_slice(&1u16.to_le_bytes());
        file.extend_from_slice(&32u16.to_le_bytes());
        for _ in 0..6 {
            file.extend_from_slice(&0u32.to_le_bytes());
        }
        file.extend_from_slice(&px);
        let _ = std::fs::write(path, file);
    }
}
