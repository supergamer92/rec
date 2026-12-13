//! Screen capture with Windows.Graphics.Capture, straight into D3D11 textures on
//! the graphics card that encodes them.

use anyhow::{Context, Result, anyhow, bail};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::Duration;
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_FLAG_DO_NOT_WAIT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAS_STILL_DRAWING;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::Interface;

const NVIDIA: u32 = 0x10DE;

/// A D3D11 device on the NVIDIA card (the encoder only takes textures from its own
/// card; Windows copies the screen across if the monitor hangs off another one).
pub fn nvidia_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut i = 0;
        let adapter: IDXGIAdapter1 = loop {
            let Ok(a) = factory.EnumAdapters1(i) else { bail!("no NVIDIA graphics card") };
            if a.GetDesc1().is_ok_and(|d| d.VendorId == NVIDIA) {
                break a;
            }
            i += 1;
        };
        let (mut device, mut context) = (None, None);
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .context("creating a D3D11 device")?;
        let (device, context) = (device.ok_or_else(|| anyhow!("no device"))?, context.ok_or_else(|| anyhow!("no device context"))?);
        // The capture and the encoder's driver threads share this device.
        if let Ok(mt) = context.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }
        Ok((device, context))
    }
}

pub struct Frame {
    /// When Windows composed it: QPC time in 100 ns units.
    pub time: i64,
    pub width: u32,
    pub height: u32,
    // Dropping it hands the buffer back to the pool.
    frame: Direct3D11CaptureFrame,
}

impl Frame {
    /// Its picture, on the graphics card. (Asked for only when the frame gets used.)
    fn texture(&self) -> Option<ID3D11Texture2D> {
        let access: IDirect3DDxgiInterfaceAccess = self.frame.Surface().ok()?.cast().ok()?;
        unsafe { access.GetInterface().ok() }
    }
}

pub struct Capture {
    pub device: ID3D11Device,
    context: ID3D11DeviceContext,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    item: GraphicsCaptureItem,
    arrived: Receiver<()>,
    closed: Arc<AtomicBool>,
    tokens: (i64, i64),
}

impl Capture {
    /// Starts capturing monitor `hmon`, to record `fps` pictures a second from.
    pub fn new(hmon: isize, cursor: bool, fps: u32) -> Result<Self> {
        let (device, context) = nvidia_device()?;
        unsafe {
            let dxgi: IDXGIDevice = device.cast()?;
            let d3d: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()?;
            let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
            let item: GraphicsCaptureItem = interop.CreateForMonitor(HMONITOR(hmon as *mut _)).context("opening the monitor for capture")?;
            let size = item.Size()?;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&d3d, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, size)?;
            let session = pool.CreateCaptureSession(&item)?;
            // None of these exist on every Windows version; capture works without.
            let _ = session.SetIsCursorCaptureEnabled(cursor);
            let _ = session.SetIsBorderRequired(false);
            // Up to four screen frames per picture. A monitor faster than the
            // recording (144 Hz at 60) rarely refreshes right when a picture is
            // due; with every refresh to pick from, each picture gets a frame
            // close to its time and motion stays even. (Asking Windows for only
            // the frames that get used was tried: it left out a third of them at
            // most, for no CPU saving that could be measured.)
            let _ = session.SetMinUpdateInterval(TimeSpan { Duration: 10_000_000 / (fps.max(1) as i64 * 4) });

            let (tx, arrived) = channel::<()>();
            let frame_token = pool.FrameArrived(&TypedEventHandler::new(move |_, _| {
                let _ = tx.send(());
                Ok(())
            }))?;
            let closed = Arc::new(AtomicBool::new(false));
            let flag = closed.clone();
            let closed_token = item.Closed(&TypedEventHandler::new(move |_, _| {
                flag.store(true, Ordering::Relaxed);
                Ok(())
            }))?;
            session.StartCapture().context("starting capture")?;
            Ok(Self { device, context, pool, session, item, arrived, closed, tokens: (frame_token, closed_token) })
        }
    }

    /// The monitor went away (unplugged, display mode torn down).
    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    /// Waits up to `timeout` for word of a new frame.
    pub fn wait(&self, timeout: Duration) {
        match self.arrived.recv_timeout(timeout) {
            Ok(()) => while self.arrived.try_recv().is_ok() {},
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {}
        }
    }

    /// The next frame waiting in the pool, if any.
    pub fn next(&self) -> Option<Frame> {
        let frame = self.pool.TryGetNextFrame().ok()?;
        let time = frame.SystemRelativeTime().ok()?.Duration;
        let size = frame.ContentSize().ok()?;
        Some(Frame { time, width: size.Width.max(0) as u32, height: size.Height.max(0) as u32, frame })
    }


    /// Copies the top-left `width`x`height` of `frame` into `to` (the encoder's input).
    pub fn copy(&self, frame: &Frame, to: &ID3D11Texture2D, width: u32, height: u32) {
        self.copy_area(frame, to, 0, 0, width, height);
    }

    /// Copies `width`x`height` of `frame` at (`x`, `y`) to the top-left of `to`.
    pub fn copy_area(&self, frame: &Frame, to: &ID3D11Texture2D, x: u32, y: u32, width: u32, height: u32) {
        let Some(texture) = frame.texture() else { return };
        let area = D3D11_BOX { left: x, top: y, front: 0, right: x + width, bottom: y + height, back: 1 };
        unsafe { self.context.CopySubresourceRegion(to, 0, 0, 0, 0, &texture, 0, Some(&area)) };
    }

    /// Hands everything asked of the graphics card so far over to it.
    pub fn flush(&self) {
        unsafe { self.context.Flush() };
    }

    /// A texture the CPU can read, for `read_back`.
    pub fn staging(&self, width: u32, height: u32) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut tex = None;
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex))? };
        tex.ok_or_else(|| anyhow!("no staging texture"))
    }

    /// The top-left `width`x`height` of a staging texture as a `full_w`x`full_h`
    /// BGRA picture (the rest black). `Ok(None)`: the graphics card hasn't finished
    /// the copy into it yet; ask again shortly. Never waits.
    pub fn read_back(&self, staging: &ID3D11Texture2D, width: u32, height: u32, full_w: u32, full_h: u32) -> Result<Option<Vec<u8>>> {
        unsafe {
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            match self.context.Map(staging, 0, D3D11_MAP_READ, D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32, Some(&mut map)) {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAS_STILL_DRAWING => return Ok(None),
                Err(e) => return Err(e.into()),
            }
            let mut out = vec![0u8; (full_w * full_h * 4) as usize];
            let row = (width.min(full_w) * 4) as usize;
            for y in 0..height.min(full_h) as usize {
                let src = std::slice::from_raw_parts((map.pData as *const u8).add(y * map.RowPitch as usize), row);
                out[y * full_w as usize * 4..][..row].copy_from_slice(src);
            }
            self.context.Unmap(staging, 0);
            Ok(Some(out))
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.pool.RemoveFrameArrived(self.tokens.0);
        let _ = self.item.RemoveClosed(self.tokens.1);
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}
