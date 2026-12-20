//! Captures a single window's client area with Windows.Graphics.Capture. Works for DirectX games in windowed or
//! borderless mode, even when other windows overlap the game.
//!
//! Frames are copied GPU → CPU through a staging texture cropped to the client area, so only the game's pixels
//! cross the bus. WGC only produces frames when the window's content changes.
//!
//! On an HDR screen the window is captured in 16-bit float and turned back into the 8-bit pixels the game drew
//! ([`crate::scrgb`]): captured in 8 bits there, Windows clips it, greys come out lighter and bright ones white.
//! Which screen the window is on, and how it is set, is looked at again every [`DISPLAY_EVERY`].
//!
//! The pool holds [`FRAME_POOL_BUFFERS`] frames and takes no new one while they wait to be fetched, so the frame
//! found waiting after a pause is as old as the pause. A waiting frame older than [`STALE_AFTER`] is therefore
//! only kept in hand while the next one is waited for ([`FRESH_WAIT`] at most): that one shows the game as it is
//! now.

use std::mem::size_of;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::thread;
use std::time::{Duration, Instant};

use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{E_FAIL, HMODULE, HWND, POINT, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, IsWindow};
use windows::core::{Error, IInspectable, Interface, Result, factory};

use crate::display::DisplayColor;
use crate::scrgb::ScRgb;

const EIGHT_BIT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;
const FLOAT: DirectXPixelFormat = DirectXPixelFormat::R16G16B16A16Float;
const FRAME_POOL_BUFFERS: i32 = 2;

/// A frame found waiting that is older than this sat in a full pool: the game has drawn others since.
const STALE_AFTER: Duration = Duration::from_millis(30);

/// How long the frame after a stale one is waited for, at most: a game drawing 20 times a second has one by then.
/// None by then (a still picture, a game throttled in the background): the waiting frame is the picture as it
/// stands, and is handed out.
const FRESH_WAIT: Duration = Duration::from_millis(50);

/// How often the window's screen is looked at again: HDR switched on or off, the window on another monitor.
const DISPLAY_EVERY: Duration = Duration::from_secs(2);

/// A captured picture: 8-bit sRGB, three bytes a pixel (red, green, blue), rows top to bottom.
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
}

/// How far a frame captured off an HDR screen goes over SDR white.
#[derive(Clone, Copy, Debug)]
pub struct Range {
    /// The share of its pixels with a channel over SDR white (0 to 1).
    pub share_over: f64,
    /// Its brightest channel, in whites.
    pub brightest: f32,
}

pub struct WindowCapture {
    hwnd: HWND,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    winrt_device: IDirect3DDevice,
    // Kept alive for the session: dropping the item ends the capture.
    _item: GraphicsCaptureItem,
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    arrived: Receiver<()>,
    closed: Arc<AtomicBool>,
    pool_size: SizeInt32,
    staging: Option<Staging>,
    format: DirectXPixelFormat,
    display: DisplayColor,
    display_at: Instant,
    scrgb: Option<ScRgb>,
    refused: Option<String>,
    measures: bool,
    last_range: Option<Range>,
}

struct Staging {
    texture: ID3D11Texture2D,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
}

impl WindowCapture {
    /// Starts capturing `hwnd`. The process must have the Windows Runtime initialised (see `main`).
    pub fn new(hwnd: HWND) -> Result<Self> {
        if !GraphicsCaptureSession::IsSupported()? {
            return Err(Error::new(
                E_FAIL,
                "Windows.Graphics.Capture is not available on this system",
            ));
        }

        let (device, context) = create_device()?;
        let winrt_device = create_winrt_device(&device)?;

        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        // SAFETY: `hwnd` is a window handle; a stale one makes the call fail, which is returned.
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd)? };

        let closed = Arc::new(AtomicBool::new(false));
        let closed_by_item = Arc::clone(&closed);
        item.Closed(
            &TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
                closed_by_item.store(true, Ordering::SeqCst);
                Ok(())
            }),
        )?;

        let display = DisplayColor::of_window(hwnd);
        let pool_size = item.Size()?;
        let mut format = if display.hdr { FLOAT } else { EIGHT_BIT };
        let mut refused = None;
        let frame_pool = match Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            format,
            FRAME_POOL_BUFFERS,
            pool_size,
        ) {
            Ok(pool) => pool,
            Err(error) if format == FLOAT => {
                // This GPU or driver won't capture in 16-bit float: in 8 bits, and said.
                format = EIGHT_BIT;
                refused = Some(error.message());
                Direct3D11CaptureFramePool::CreateFreeThreaded(
                    &winrt_device,
                    format,
                    FRAME_POOL_BUFFERS,
                    pool_size,
                )?
            }
            Err(error) => return Err(error),
        };

        let (sender, arrived) = channel();
        frame_pool.FrameArrived(
            &TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |_, _| {
                let _ = sender.send(());
                Ok(())
            }),
        )?;

        let session = frame_pool.CreateCaptureSession(&item)?;
        // Neither is there on older Windows 10 builds, and the border may be refused: both only affect looks.
        let _ = session.SetIsCursorCaptureEnabled(false);
        let _ = session.SetIsBorderRequired(false);
        session.StartCapture()?;

        Ok(Self {
            hwnd,
            device,
            context,
            winrt_device,
            _item: item,
            frame_pool,
            session,
            arrived,
            closed,
            pool_size,
            staging: None,
            format,
            display,
            display_at: Instant::now(),
            scrgb: None,
            refused,
            measures: false,
            last_range: None,
        })
    }

    /// True once the captured window has been closed. The window itself is asked too: the capture item's own
    /// notice doesn't always come (seen 2026-12-20: none when the window's process was ended).
    pub fn is_closed(&self) -> bool {
        // SAFETY: takes any handle.
        self.closed.load(Ordering::SeqCst) || !unsafe { IsWindow(Some(self.hwnd)) }.as_bool()
    }

    /// Whether the frames hold the colours the game drew: off an SDR screen always, off an HDR one when captured in
    /// 16-bit float. False only where that was refused (8 bits off an HDR screen: Windows clips the picture).
    pub fn colours_as_drawn(&self) -> bool {
        self.format == FLOAT || !self.display.hdr
    }

    /// How the window is captured, for the log.
    pub fn mode(&self) -> String {
        if self.format == FLOAT {
            format!(
                "{}: captured in 16-bit float, colours put back as the game drew them",
                self.display
            )
        } else if self.display.hdr {
            let why = self
                .refused
                .as_deref()
                .map(|why| format!(" (16-bit float was refused: {})", why.trim()))
                .unwrap_or_default();
            format!(
                "{}: captured in 8 bits, as Windows clips it{why}",
                self.display
            )
        } else {
            self.display.to_string()
        }
    }

    /// Measure how far each frame goes over SDR white ([`Self::last_range`]); costs time.
    pub fn set_measures(&mut self, measures: bool) {
        self.measures = measures;
    }

    /// With [`Self::set_measures`], off an HDR screen: how far the last frame went over SDR white. An SDR picture
    /// has nothing over it; a lot is HDR content, or Auto HDR at work.
    pub fn last_range(&self) -> Option<Range> {
        self.last_range
    }

    /// Waits up to `timeout` for a frame newer than the previous one and returns it, or `None` if none arrived (the
    /// game is minimised or its picture didn't change). A frame that waited in the pool through a pause is passed
    /// over for the next one (see the module's notes).
    pub fn try_capture(&mut self, timeout: Duration) -> Result<Option<Image>> {
        self.look_at_the_display();

        let mut frame = self.take_latest();
        if frame.is_none() && !self.is_closed() && self.arrived.recv_timeout(timeout).is_ok() {
            frame = self.take_latest();
        }

        let Some(mut frame) = frame else {
            return Ok(None);
        };

        if self.is_closed() {
            let _ = frame.Close(); // a last frame of a window on its way out: not the game's picture
            return Ok(None);
        }

        if let Some(fresher) = self.fresher(&frame, timeout) {
            let _ = frame.Close();
            frame = fresher;
        }

        let image = self.copy(&frame);
        let _ = frame.Close();
        image
    }

    /// The window's screen looked at again, now and then, and the capture's format changed to suit it.
    fn look_at_the_display(&mut self) {
        if self.display_at.elapsed() < DISPLAY_EVERY {
            return;
        }

        self.display = DisplayColor::of_window(self.hwnd);
        self.display_at = Instant::now();
        let wanted = if self.display.hdr && self.refused.is_none() {
            FLOAT
        } else {
            EIGHT_BIT
        };
        if wanted == self.format {
            return;
        }

        match self.frame_pool.Recreate(
            &self.winrt_device,
            wanted,
            FRAME_POOL_BUFFERS,
            self.pool_size,
        ) {
            Ok(()) => self.format = wanted,
            Err(error) if wanted == FLOAT => self.refused = Some(error.message()),
            Err(_) => {}
        }
    }

    /// Drains the pool and keeps only the newest frame in it (which is as old as the time since the last drain).
    fn take_latest(&self) -> Option<Direct3D11CaptureFrame> {
        let mut latest: Option<Direct3D11CaptureFrame> = None;
        while let Ok(next) = self.frame_pool.TryGetNextFrame() {
            if let Some(older) = latest.replace(next) {
                let _ = older.Close();
            }
        }

        latest
    }

    /// The frame after `waiting`, when that one is stale and another comes in time. The waiting one stays in hand
    /// meanwhile: the pool's other buffer is free for the next.
    fn fresher(
        &self,
        waiting: &Direct3D11CaptureFrame,
        timeout: Duration,
    ) -> Option<Direct3D11CaptureFrame> {
        let wait = timeout.min(FRESH_WAIT);
        if wait.is_zero() || age(waiting) <= STALE_AFTER {
            return None;
        }

        while self.arrived.try_recv().is_ok() {} // set by frames long fetched; one arriving from here on sets it again
        self.take_latest().or_else(|| {
            self.arrived
                .recv_timeout(wait)
                .ok()
                .and_then(|()| self.take_latest())
        })
    }

    fn copy(&mut self, frame: &Direct3D11CaptureFrame) -> Result<Option<Image>> {
        let content = frame.ContentSize()?;
        if content != self.pool_size {
            // The window was resized: the next frames come at the new size.
            self.pool_size = content;
            self.frame_pool.Recreate(
                &self.winrt_device,
                self.format,
                FRAME_POOL_BUFFERS,
                content,
            )?;
        }

        let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        // SAFETY: a capture frame's surface is a D3D11 texture on the device the pool was made with.
        let texture: ID3D11Texture2D = unsafe { access.GetInterface()? };
        let mut description = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `description` is valid for writes.
        unsafe { texture.GetDesc(&mut description) };

        let Some(region) = client_region(self.hwnd, description.Width, description.Height) else {
            return Ok(None);
        };

        // The frame's own format: one captured before the format changed is still in the old one.
        let is_float = description.Format == DXGI_FORMAT_R16G16B16A16_FLOAT;
        if !is_float
            && description.Format != DXGI_FORMAT_B8G8R8A8_UNORM
            && description.Format != DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
        {
            return Err(Error::new(
                E_FAIL,
                format!(
                    "the frame came in an unexpected format ({})",
                    description.Format.0
                ),
            ));
        }

        let staging = self.staging(region.width, region.height, description.Format)?;
        let source = D3D11_BOX {
            left: region.x,
            top: region.y,
            front: 0,
            right: region.x + region.width,
            bottom: region.y + region.height,
            back: 1,
        };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: both textures belong to this device and share a format; the box lies inside the source.
        unsafe {
            self.context
                .CopySubresourceRegion(&staging, 0, 0, 0, 0, &texture, 0, Some(&source));
            self.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        }

        let (width, height, pitch) = (
            region.width as usize,
            region.height as usize,
            mapped.RowPitch as usize,
        );
        let bytes_per_pixel = if is_float { 8 } else { 4 };
        // SAFETY: a mapped staging texture is `height` rows of `RowPitch` bytes, each row holding at least
        // `width` pixels; it stays mapped until `Unmap` below, after the last use of `data`.
        let data = unsafe {
            std::slice::from_raw_parts(
                mapped.pData.cast::<u8>(),
                pitch * (height - 1) + width * bytes_per_pixel,
            )
        };

        let mut rgb = vec![0u8; width * height * 3];
        if is_float {
            let white = self.display.sdr_white_nits.round();
            if self
                .scrgb
                .as_ref()
                .is_none_or(|scrgb| scrgb.sdr_white_nits() != white)
            {
                self.scrgb = Some(ScRgb::new(white)); // the brightness slider moved, or the first frame
            }

            let scrgb = self.scrgb.as_ref().expect("made above");
            from_float(scrgb, data, pitch, width, &mut rgb);
            self.last_range = self
                .measures
                .then(|| measure(scrgb, data, pitch, width, height));
        } else {
            self.last_range = None;
            from_bgra(data, pitch, width, &mut rgb); // an SDR screen's picture is as drawn
        }

        // SAFETY: mapped above, and `data` isn't used past this point.
        unsafe { self.context.Unmap(&staging, 0) };

        Ok(Some(Image {
            width: region.width,
            height: region.height,
            rgb,
        }))
    }

    /// The CPU-readable texture frames are copied into, made anew when the size or format changes.
    fn staging(&mut self, width: u32, height: u32, format: DXGI_FORMAT) -> Result<ID3D11Texture2D> {
        if let Some(staging) = &self.staging
            && staging.width == width
            && staging.height == height
            && staging.format == format
        {
            return Ok(staging.texture.clone());
        }

        let description = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut texture = None;
        // SAFETY: the description is complete and `texture` is valid for writes.
        unsafe {
            self.device
                .CreateTexture2D(&description, None, Some(&mut texture))?
        };
        let texture = texture.ok_or_else(|| Error::new(E_FAIL, "no staging texture was made"))?;
        self.staging = Some(Staging {
            texture: texture.clone(),
            width,
            height,
            format,
        });
        Ok(texture)
    }
}

impl Drop for WindowCapture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
    }
}

struct Region {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

/// WGC frames cover the window's visible bounds (title bar and borders included); this is the client area's place
/// inside that surface. `None` when there is nothing of it (a minimised window).
fn client_region(hwnd: HWND, surface_width: u32, surface_height: u32) -> Option<Region> {
    let whole = Region {
        x: 0,
        y: 0,
        width: surface_width,
        height: surface_height,
    };
    let (mut client, mut bounds, mut origin) = (RECT::default(), RECT::default(), POINT::default());
    // SAFETY: the three structs are valid for writes, and `bounds` is the RECT the attribute asks for.
    let known = unsafe {
        GetClientRect(hwnd, &mut client).is_ok()
            && ClientToScreen(hwnd, &mut origin).as_bool()
            && DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&raw mut bounds).cast(),
                size_of::<RECT>() as u32,
            )
            .is_ok()
    };

    let region = if known {
        let x = (origin.x - bounds.left).clamp(0, surface_width as i32);
        let y = (origin.y - bounds.top).clamp(0, surface_height as i32);
        let width = (client.right - client.left).min(surface_width as i32 - x);
        let height = (client.bottom - client.top).min(surface_height as i32 - y);
        if width <= 0 || height <= 0 {
            return None;
        }

        Region {
            x: x as u32,
            y: y as u32,
            width: width as u32,
            height: height as u32,
        }
    } else {
        whole
    };

    (region.width > 0 && region.height > 0).then_some(region)
}

/// Rows of 16-bit float pixels into `rgb` by the table, shared out over a few threads (3440×1440 is 15 million
/// lookups).
fn from_float(scrgb: &ScRgb, data: &[u8], pitch: usize, width: usize, rgb: &mut [u8]) {
    let height = rgb.len() / (width * 3);
    let threads = thread::available_parallelism()
        .map_or(1, |n| n.get() / 2)
        .clamp(1, 8);
    let rows_per_band = height.div_ceil(threads);
    thread::scope(|scope| {
        for (band, out) in rgb.chunks_mut(rows_per_band * width * 3).enumerate() {
            scope.spawn(move || {
                for (i, row_out) in out.chunks_exact_mut(width * 3).enumerate() {
                    let start = (band * rows_per_band + i) * pitch;
                    scrgb.convert_row(&data[start..start + width * 8], row_out);
                }
            });
        }
    });
}

/// Rows of 8-bit BGRA pixels into `rgb`.
fn from_bgra(data: &[u8], pitch: usize, width: usize, rgb: &mut [u8]) {
    for (row, row_out) in rgb.chunks_exact_mut(width * 3).enumerate() {
        let start = row * pitch;
        let row_in = data[start..start + width * 4].as_chunks::<4>().0;
        for (from, to) in row_in.iter().zip(row_out.as_chunks_mut::<3>().0) {
            to[0] = from[2];
            to[1] = from[1];
            to[2] = from[0];
        }
    }
}

fn measure(scrgb: &ScRgb, data: &[u8], pitch: usize, width: usize, height: usize) -> Range {
    let (mut over, mut brightest) = (0usize, 0f32);
    for row in 0..height {
        let (in_row, most) = scrgb.measure_row(&data[row * pitch..row * pitch + width * 8]);
        over += in_row;
        brightest = brightest.max(most);
    }

    Range {
        share_over: over as f64 / (width * height).max(1) as f64,
        brightest,
    }
}

/// The time since Windows captured a frame (its stamp is on the performance counter's clock).
fn age(frame: &Direct3D11CaptureFrame) -> Duration {
    let Ok(captured) = frame.SystemRelativeTime() else {
        return Duration::ZERO;
    };

    let (mut ticks, mut per_second) = (0i64, 0i64);
    // SAFETY: both are valid for writes.
    let read = unsafe {
        QueryPerformanceCounter(&mut ticks).is_ok()
            && QueryPerformanceFrequency(&mut per_second).is_ok()
    };
    if !read || per_second <= 0 {
        return Duration::ZERO;
    }

    // A TimeSpan counts in 100 ns.
    let now = i128::from(ticks) * 10_000_000 / i128::from(per_second);
    let hundred_ns = (now - i128::from(captured.duration)).max(0) as u64;
    Duration::from_nanos(hundred_ns.saturating_mul(100))
}

fn create_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let (mut device, mut context) = (None, None);
    // SAFETY: the out pointers are valid for writes.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[
                D3D_FEATURE_LEVEL_11_1,
                D3D_FEATURE_LEVEL_11_0,
                D3D_FEATURE_LEVEL_10_1,
            ]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
    }

    match (device, context) {
        (Some(device), Some(context)) => Ok((device, context)),
        _ => Err(Error::new(E_FAIL, "no Direct3D 11 device was made")),
    }
}

fn create_winrt_device(device: &ID3D11Device) -> Result<IDirect3DDevice> {
    let dxgi: IDXGIDevice = device.cast()?;
    // SAFETY: `dxgi` is a live DXGI device.
    unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast() }
}
