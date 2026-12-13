//! NVIDIA's hardware encoder, called directly (nvEncodeAPI64.dll, part of the
//! graphics driver): a D3D11 texture goes in, H.264 comes out. No ffmpeg between.
//!
//! The API's structs are big and mostly reserved space, so they're handled here as
//! zeroed blocks with the few fields we use written at their offsets. Sizes, offsets
//! and constants are those of the SDK 12.1 header (drivers 531.61 and newer), as
//! printed by a C program compiled against it; newer drivers accept older versions.

use anyhow::{Result, anyhow, bail};
use std::ffi::{CStr, c_char, c_void};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::core::Interface;

const API_VERSION: u32 = 12 | (1 << 24);
const fn ver(v: u32) -> u32 {
    API_VERSION | (v << 16) | (0x7 << 28)
}
const HIGH_BIT: u32 = 1 << 31;

const FUNCTION_LIST_VER: u32 = ver(2);
const OPEN_SESSION_VER: u32 = ver(1);
const INITIALIZE_VER: u32 = ver(6) | HIGH_BIT;
const CONFIG_VER: u32 = ver(8) | HIGH_BIT;
const PRESET_CONFIG_VER: u32 = ver(4) | HIGH_BIT;
const CREATE_BITSTREAM_VER: u32 = ver(1);
const REGISTER_VER: u32 = ver(4);
const MAP_VER: u32 = ver(4);
const PIC_VER: u32 = ver(6) | HIGH_BIT;
const LOCK_VER: u32 = ver(1) | HIGH_BIT;

#[repr(C)]
#[derive(Clone, Copy)]
struct Guid(u32, u16, u16, [u8; 8]);
const CODEC_H264: Guid = Guid(0x6bc82762, 0x4e63, 0x4ca4, [0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf]);
const PRESET_P4: Guid = Guid(0x90a7b826, 0xdf06, 0x4862, [0xb9, 0xd2, 0xcd, 0x6d, 0x73, 0xa0, 0x86, 0x81]);
const PROFILE_HIGH: Guid = Guid(0xe7cbc309, 0x4f7a, 0x4b89, [0xaf, 0x2a, 0xd5, 0x37, 0xc9, 0x2b, 0xe3, 0x10]);

const DEVICE_TYPE_DIRECTX: u32 = 0;
const BUFFER_FORMAT_ARGB: u32 = 0x0100_0000;
const RC_VBR: u32 = 1;
const TUNING_HIGH_QUALITY: u32 = 1;
const PIC_STRUCT_FRAME: u32 = 1;
const PIC_FLAG_FORCEIDR: u32 = 2;
const PIC_FLAG_OUTPUT_SPSPPS: u32 = 4;
const PIC_TYPE_IDR: u32 = 3;
const RESOURCE_TYPE_DIRECTX: u32 = 0;
const INFINITE_GOP: u32 = 0xFFFF_FFFF;
const BT709: u32 = 1;

/// A zeroed API struct of `N` bytes; fields are written and read at their offsets.
#[repr(C, align(8))]
struct Blob<const N: usize>([u8; N]);

impl<const N: usize> Blob<N> {
    fn new(version: u32) -> Box<Self> {
        let mut b = Box::new(Self([0; N]));
        b.put(0, version);
        b
    }
    fn put<T: Copy>(&mut self, off: usize, v: T) {
        assert!(off + size_of::<T>() <= N);
        unsafe { std::ptr::write_unaligned(self.0.as_mut_ptr().add(off).cast::<T>(), v) }
    }
    fn get<T: Copy>(&self, off: usize) -> T {
        assert!(off + size_of::<T>() <= N);
        unsafe { std::ptr::read_unaligned(self.0.as_ptr().add(off).cast::<T>()) }
    }
    fn ptr(&mut self) -> *mut c_void {
        self.0.as_mut_ptr().cast()
    }
}

// Struct sizes.
const SZ_FUNCTION_LIST: usize = 2552;
const SZ_OPEN_SESSION: usize = 1552;
const SZ_INITIALIZE: usize = 1808;
const SZ_CONFIG: usize = 3584;
const SZ_PRESET_CONFIG: usize = 5128;
const SZ_CREATE_BITSTREAM: usize = 776;
const SZ_REGISTER: usize = 1536;
const SZ_MAP: usize = 1544;
const SZ_PIC: usize = 3360;
const SZ_LOCK: usize = 1552;

// NV_ENC_CONFIG field offsets (rate control at 40, the H.264 part at 168).
const CFG_PROFILE: usize = 4;
const CFG_GOP: usize = 20;
const CFG_FRAME_INTERVAL_P: usize = 24;
const RC: usize = 40;
const RC_MODE: usize = RC + 4;
const RC_AVG_BITRATE: usize = RC + 20;
const RC_MAX_BITRATE: usize = RC + 24;
const RC_VBV_SIZE: usize = RC + 28;
const RC_TARGET_QUALITY: usize = RC + 88;
const RC_TARGET_QUALITY_LSB: usize = RC + 89;
const H264: usize = 168;
const H264_FLAGS: usize = H264;
const H264_FLAG_OUTPUT_AUD: u32 = 1 << 6;
const H264_FLAG_DISABLE_SPSPPS: u32 = 1 << 7;
const H264_FLAG_REPEAT_SPSPPS: u32 = 1 << 12;
const H264_IDR_PERIOD: usize = H264 + 8;
const H264_SLICE_MODE: usize = H264 + 64;
const H264_SLICE_MODE_DATA: usize = H264 + 68;
const VUI: usize = H264 + 72;
const VUI_SIGNAL_TYPE_PRESENT: usize = VUI + 8;
const VUI_FULL_RANGE: usize = VUI + 16;
const VUI_COLOUR_DESC_PRESENT: usize = VUI + 20;
const VUI_PRIMARIES: usize = VUI + 24;
const VUI_TRANSFER: usize = VUI + 28;
const VUI_MATRIX: usize = VUI + 32;

type Status = i32;
type Enc = *mut c_void;

/// The functions we call, read out of the driver's function table.
#[derive(Clone, Copy)]
struct Api {
    open_session: unsafe extern "system" fn(*mut c_void, *mut Enc) -> Status,
    preset_config: unsafe extern "system" fn(Enc, Guid, Guid, u32, *mut c_void) -> Status,
    initialize: unsafe extern "system" fn(Enc, *mut c_void) -> Status,
    create_bitstream: unsafe extern "system" fn(Enc, *mut c_void) -> Status,
    destroy_bitstream: unsafe extern "system" fn(Enc, *mut c_void) -> Status,
    encode: unsafe extern "system" fn(Enc, *mut c_void) -> Status,
    lock: unsafe extern "system" fn(Enc, *mut c_void) -> Status,
    unlock: unsafe extern "system" fn(Enc, *mut c_void) -> Status,
    map: unsafe extern "system" fn(Enc, *mut c_void) -> Status,
    unmap: unsafe extern "system" fn(Enc, *mut c_void) -> Status,
    destroy: unsafe extern "system" fn(Enc) -> Status,
    register: unsafe extern "system" fn(Enc, *mut c_void) -> Status,
    unregister: unsafe extern "system" fn(Enc, *mut c_void) -> Status,
    last_error: unsafe extern "system" fn(Enc) -> *const c_char,
}

/// Loads the driver's encoder library once. Err = no NVIDIA encoder here (or a
/// driver older than the API version we speak).
fn api() -> Result<Api> {
    static API: std::sync::OnceLock<std::result::Result<Api, String>> = std::sync::OnceLock::new();
    API.get_or_init(|| unsafe { load().map_err(|e| format!("{e:#}")) }).clone().map_err(|e| anyhow!(e))
}

unsafe fn load() -> Result<Api> {
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    unsafe {
        let name: Vec<u16> = "nvEncodeAPI64.dll\0".encode_utf16().collect();
        let lib = LoadLibraryW(name.as_ptr());
        if lib.is_null() {
            bail!("nvEncodeAPI64.dll not found (no NVIDIA driver)");
        }
        let Some(max_version) = GetProcAddress(lib, c"NvEncodeAPIGetMaxSupportedVersion".as_ptr().cast()) else {
            bail!("nvEncodeAPI64.dll has no version function");
        };
        let max_version: unsafe extern "system" fn(*mut u32) -> Status = std::mem::transmute(max_version);
        let mut v = 0u32;
        let st = max_version(&mut v);
        // (major << 4) | minor
        if st != 0 || v < (12 << 4 | 1) {
            bail!("NVIDIA driver too old for the built-in encoder (API {}.{})", v >> 4, v & 0xF);
        }
        let Some(create) = GetProcAddress(lib, c"NvEncodeAPICreateInstance".as_ptr().cast()) else {
            bail!("nvEncodeAPI64.dll has no create function");
        };
        let create: unsafe extern "system" fn(*mut c_void) -> Status = std::mem::transmute(create);
        let mut list = Blob::<SZ_FUNCTION_LIST>::new(FUNCTION_LIST_VER);
        let st = create(list.ptr());
        if st != 0 {
            bail!("NvEncodeAPICreateInstance failed ({st})");
        }
        // Offsets of the function pointers in NV_ENCODE_API_FUNCTION_LIST.
        let f = |off: usize| -> Result<*const c_void> {
            let p: *const c_void = list.get(off);
            if p.is_null() { Err(anyhow!("encoder function at {off} missing")) } else { Ok(p) }
        };
        Ok(Api {
            initialize: std::mem::transmute(f(96)?),
            create_bitstream: std::mem::transmute(f(120)?),
            destroy_bitstream: std::mem::transmute(f(128)?),
            encode: std::mem::transmute(f(136)?),
            lock: std::mem::transmute(f(144)?),
            unlock: std::mem::transmute(f(152)?),
            map: std::mem::transmute(f(208)?),
            unmap: std::mem::transmute(f(216)?),
            destroy: std::mem::transmute(f(224)?),
            open_session: std::mem::transmute(f(240)?),
            register: std::mem::transmute(f(248)?),
            unregister: std::mem::transmute(f(256)?),
            last_error: std::mem::transmute(f(304)?),
            preset_config: std::mem::transmute(f(320)?),
        })
    }
}

/// Is NVIDIA's encoder library present and new enough?
pub fn available() -> bool {
    api().is_ok()
}

pub struct Encoder {
    api: Api,
    enc: Enc,
    bitstream: *mut c_void,
    registered: *mut c_void,
    texture: ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
    frames: u32,
}

// Used from the one engine thread that owns it.
unsafe impl Send for Encoder {}

impl Encoder {
    /// An H.264 encoder for `width`x`height` pictures at constant quality `cq`
    /// (same settings the ffmpeg path asks for: preset P4, tuned for quality, no
    /// B-frames). Keyframes come only when asked for.
    pub fn new(device: &ID3D11Device, width: u32, height: u32, fps: u32, cq: u32) -> Result<Self> {
        let api = api()?;
        unsafe {
            let mut open = Blob::<SZ_OPEN_SESSION>::new(OPEN_SESSION_VER);
            open.put(4, DEVICE_TYPE_DIRECTX);
            open.put(8, device.as_raw());
            open.put(24, API_VERSION);
            let mut enc: Enc = std::ptr::null_mut();
            let st = (api.open_session)(open.ptr(), &mut enc);
            if st != 0 || enc.is_null() {
                // A failed open still hands back a session that has to be closed.
                if !enc.is_null() {
                    (api.destroy)(enc);
                }
                bail!("can't open an encoder session ({})", status_name(st));
            }
            // From here on `this` closes the session if anything fails.
            let texture = input_texture(device, width, height)?;
            let mut this = Self { api, enc, bitstream: std::ptr::null_mut(), registered: std::ptr::null_mut(), texture, width, height, frames: 0 };

            // Start from the driver's own settings for this preset, then adjust.
            let mut preset = Blob::<SZ_PRESET_CONFIG>::new(PRESET_CONFIG_VER);
            preset.put(8, CONFIG_VER);
            this.check((api.preset_config)(enc, CODEC_H264, PRESET_P4, TUNING_HIGH_QUALITY, preset.ptr()), "reading the preset")?;
            let mut cfg = Blob::<SZ_CONFIG>::new(CONFIG_VER);
            cfg.0.copy_from_slice(&preset.0[8..8 + SZ_CONFIG]);
            cfg.put(0, CONFIG_VER);
            cfg.put(CFG_PROFILE, PROFILE_HIGH);
            cfg.put(CFG_GOP, INFINITE_GOP);
            cfg.put(CFG_FRAME_INTERVAL_P, 1i32);
            cfg.put(RC_MODE, RC_VBR);
            // Constant quality: no average to aim for; the preset's own average
            // stays as the ceiling (as ffmpeg's `-rc vbr -cq N -b:v 0` does).
            let preset_avg: u32 = cfg.get(RC_AVG_BITRATE);
            if preset_avg > 0 {
                cfg.put(RC_MAX_BITRATE, preset_avg);
            }
            cfg.put(RC_AVG_BITRATE, 0u32);
            cfg.put(RC_VBV_SIZE, 0u32);
            cfg.put(RC_TARGET_QUALITY, cq.min(51) as u8);
            cfg.put(RC_TARGET_QUALITY_LSB, 0u8);
            let flags: u32 = cfg.get(H264_FLAGS);
            cfg.put(H264_FLAGS, (flags | H264_FLAG_OUTPUT_AUD | H264_FLAG_REPEAT_SPSPPS) & !H264_FLAG_DISABLE_SPSPPS);
            cfg.put(H264_IDR_PERIOD, INFINITE_GOP);
            cfg.put(H264_SLICE_MODE, 3u32); // a fixed number of slices per picture:
            cfg.put(H264_SLICE_MODE_DATA, 1u32); // one
            // The encoder turns BGRA into YUV itself; tell it to use (and label the
            // stream as) BT.709, which is what players assume for HD video anyway.
            cfg.put(VUI_SIGNAL_TYPE_PRESENT, 1u32);
            cfg.put(VUI_FULL_RANGE, 0u32);
            cfg.put(VUI_COLOUR_DESC_PRESENT, 1u32);
            cfg.put(VUI_PRIMARIES, BT709);
            cfg.put(VUI_TRANSFER, BT709);
            cfg.put(VUI_MATRIX, BT709);

            let mut init = Blob::<SZ_INITIALIZE>::new(INITIALIZE_VER);
            init.put(4, CODEC_H264);
            init.put(20, PRESET_P4);
            init.put(36, width);
            init.put(40, height);
            init.put(44, width); // display aspect
            init.put(48, height);
            init.put(52, fps.max(1));
            init.put(56, 1u32);
            init.put(60, 0u32); // synchronous: lock() waits for the picture
            init.put(64, 1u32); // the encoder decides picture types
            init.put(88, cfg.ptr());
            init.put(96, width);
            init.put(100, height);
            init.put(136, TUNING_HIGH_QUALITY);
            this.check((api.initialize)(enc, init.ptr()), "starting the encoder")?;

            let mut bs = Blob::<SZ_CREATE_BITSTREAM>::new(CREATE_BITSTREAM_VER);
            this.check((api.create_bitstream)(enc, bs.ptr()), "creating the output buffer")?;
            this.bitstream = bs.get(16);

            let mut reg = Blob::<SZ_REGISTER>::new(REGISTER_VER);
            reg.put(4, RESOURCE_TYPE_DIRECTX);
            reg.put(8, width);
            reg.put(12, height);
            reg.put(24, this.texture.as_raw());
            reg.put(40, BUFFER_FORMAT_ARGB);
            this.check((api.register)(enc, reg.ptr()), "registering the input texture")?;
            this.registered = reg.get(32);
            Ok(this)
        }
    }

    /// The texture pictures are copied into before `encode`.
    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }

    /// Encodes what's in the input texture, appending the picture to `out`.
    /// `key` forces a keyframe (with parameter sets). Returns whether it is one.
    pub fn encode(&mut self, key: bool, out: &mut Vec<u8>) -> Result<bool> {
        let api = self.api;
        unsafe {
            let mut map = Blob::<SZ_MAP>::new(MAP_VER);
            map.put(16, self.registered);
            self.check((api.map)(self.enc, map.ptr()), "mapping the input")?;
            let mapped: *mut c_void = map.get(24);
            let format: u32 = map.get(32);

            let mut pic = Blob::<SZ_PIC>::new(PIC_VER);
            pic.put(4, self.width);
            pic.put(8, self.height);
            pic.put(12, self.width);
            pic.put(16, if key { PIC_FLAG_FORCEIDR | PIC_FLAG_OUTPUT_SPSPPS } else { 0 });
            pic.put(20, self.frames);
            pic.put(24, self.frames as u64);
            pic.put(40, mapped);
            pic.put(48, self.bitstream);
            pic.put(64, format);
            pic.put(68, PIC_STRUCT_FRAME);
            let st = (api.encode)(self.enc, pic.ptr());
            self.frames = self.frames.wrapping_add(1);
            let result = self.check(st, "encoding").and_then(|()| {
                let mut lock = Blob::<SZ_LOCK>::new(LOCK_VER);
                lock.put(8, self.bitstream);
                self.check((api.lock)(self.enc, lock.ptr()), "reading the picture")?;
                let size: u32 = lock.get(36);
                let data: *const u8 = lock.get(56);
                let kind: u32 = lock.get(64);
                if !data.is_null() {
                    out.extend_from_slice(std::slice::from_raw_parts(data, size as usize));
                }
                (api.unlock)(self.enc, self.bitstream);
                Ok(kind == PIC_TYPE_IDR)
            });
            (api.unmap)(self.enc, mapped);
            result
        }
    }

    fn check(&self, st: Status, what: &str) -> Result<()> {
        if st == 0 {
            return Ok(());
        }
        let detail = unsafe {
            let p = (self.api.last_error)(self.enc);
            if p.is_null() { String::new() } else { CStr::from_ptr(p).to_string_lossy().trim().to_string() }
        };
        bail!("encoder: {what} failed ({}{}{detail})", status_name(st), if detail.is_empty() { "" } else { ": " })
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            if !self.registered.is_null() {
                (self.api.unregister)(self.enc, self.registered);
            }
            if !self.bitstream.is_null() {
                (self.api.destroy_bitstream)(self.enc, self.bitstream);
            }
            (self.api.destroy)(self.enc);
        }
    }
}

fn input_texture(device: &ID3D11Device, width: u32, height: u32) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex))? };
    tex.ok_or_else(|| anyhow!("no input texture"))
}

fn status_name(st: Status) -> String {
    match st {
        1 => "no encode device".into(),
        2 => "unsupported device".into(),
        3 => "invalid encoder device".into(),
        4 => "invalid device".into(),
        5 => "device no longer exists".into(),
        8 => "invalid parameter".into(),
        10 => "out of memory".into(),
        12 => "unsupported parameter".into(),
        15 => "wrong struct version".into(),
        20 => "generic error".into(),
        21 => "incompatible client key".into(),
        n => format!("error {n}"),
    }
}
