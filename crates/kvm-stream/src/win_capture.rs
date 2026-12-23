//! Per-window & per-monitor GPU capture via `Windows.Graphics.Capture` (`WGC`) with GDI fallback.

use crate::vdd_display;
use kvm_core::{DisplayOutputInfo, DpiScale};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureDirtyRegionMode,
    GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11CreateDevice,
    ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, EnumDisplayMonitors, GetDC, GetMonitorInfoW, HDC,
    HMONITOR, MONITORINFOEXW, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::System::Com::CoIncrementMTAUsage;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect, GetWindowRect, IsIconic, IsWindow, IsZoomed,
};
use windows::core::{BOOL, IInspectable, Interface};

const PW_RENDERFULLCONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);
const MONITOR_PRIMARY_FLAG: u32 = 1;

fn utf16_slice_to_string(buf: &[u16]) -> String {
    let nul = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..nul]).trim().to_string()
}

struct EnumMonitorEntry {
    hmonitor: HMONITOR,
    info: DisplayOutputInfo,
    rect: RECT,
}

unsafe extern "system" fn enum_display_outputs_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _clip: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let vec_ptr = lparam.0 as *mut Vec<EnumMonitorEntry>;
    if vec_ptr.is_null() {
        return BOOL(1);
    }

    let mut mi = MONITORINFOEXW::default();
    mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: `mi` has valid `cbSize` for `GetMonitorInfoW`.
    if !unsafe { GetMonitorInfoW(hmonitor, (&raw mut mi.monitorInfo).cast()) }.as_bool() {
        return BOOL(1);
    }

    let mut dpi_x = 96u32;
    let mut dpi_y = 96u32;
    // SAFETY: Queries per-monitor effective DPI; falls back to 96 DPI.
    let dpi =
        if unsafe { GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &raw mut dpi_x, &raw mut dpi_y) }
            .is_ok()
            && dpi_x > 0
        {
            dpi_x
        } else {
            96
        };

    // SAFETY: `lparam` is the vector owned by the synchronous enumeration below.
    let list = unsafe { &mut *vec_ptr };
    let decoded_id = utf16_slice_to_string(&mi.szDevice);
    let monitor_id = if decoded_id.is_empty() {
        format!("monitor-{}", list.len() + 1)
    } else {
        decoded_id
    };
    let rc = mi.monitorInfo.rcMonitor;
    list.push(EnumMonitorEntry {
        hmonitor,
        info: DisplayOutputInfo {
            // Filled from the display configuration after enumeration.
            adapter_name: monitor_id.clone(),
            monitor_id,
            x: rc.left,
            y: rc.top,
            width: (rc.right - rc.left).max(1),
            height: (rc.bottom - rc.top).max(1),
            dpi_scale: DpiScale::from_dpi(dpi).0,
            is_primary: (mi.monitorInfo.dwFlags & MONITOR_PRIMARY_FLAG) != 0,
            is_virtual: false,
            friendly_name: String::new(),
            device_path: String::new(),
            refresh_hz: 0,
        },
        rect: rc,
    });
    BOOL(1)
}

fn enumerate_monitors_with_handles() -> Vec<EnumMonitorEntry> {
    let _dpi = vdd_display::DpiAware::enter();
    let mut entries = Vec::<EnumMonitorEntry>::new();
    let ptr: *mut Vec<EnumMonitorEntry> = &raw mut entries;
    // SAFETY: `ptr` lives for the synchronous duration of `EnumDisplayMonitors`.
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_display_outputs_proc),
            LPARAM(ptr as isize),
        );
    }
    // Indirect (virtual) monitors render through the physical GPU, so only the CCD target
    // information can tell them apart.
    let paths = vdd_display::active_paths();
    for entry in &mut entries {
        if let Some(src) = vdd_display::classify_source(&paths, &entry.info.monitor_id) {
            entry.info.is_virtual = src.virtual_only;
            if !src.friendly.is_empty() {
                entry.info.adapter_name = src.friendly.clone();
            }
            entry.info.friendly_name = src.friendly;
            entry.info.device_path = src.device_path;
            entry.info.refresh_hz = src.refresh_hz;
        }
    }
    entries
}

/// Enumerates all attached physical and virtual (`IddCx` VDD) display outputs on Windows.
pub fn probe_display_outputs() -> Vec<DisplayOutputInfo> {
    enumerate_monitors_with_handles()
        .into_iter()
        .map(|e| e.info)
        .collect()
}

/// Initializes WinRT multithreaded apartment on the current thread safely.
pub fn ensure_winrt_mta() {
    // When the last such thread ends, Windows unloads the capture DLL even if one of the DLL's own
    // threads is still running, which crashes the process. This keeps it loaded.
    static KEEP_MTA: std::sync::Once = std::sync::Once::new();
    KEEP_MTA.call_once(|| {
        // SAFETY: Kept for the life of the process, so the cookie is not needed.
        let _ = unsafe { CoIncrementMTAUsage() };
    });
    // SAFETY: `RoInitialize(RO_INIT_MULTITHREADED)` is safe to invoke redundantly per thread;
    // `RPC_E_CHANGED_MODE` or `S_FALSE` indicates an existing apartment on the thread.
    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }
}

/// Creates a D3D11 BGRA-capable device + immediate context with multithread protection enabled.
pub fn create_d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext), String> {
    let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let mut device = None;
    let mut context = None;

    // SAFETY: Standard Win32 `D3D11CreateDevice` probing hardware first then WARP fallback.
    let res = unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    };
    if res.is_err() {
        // SAFETY: Software WARP fallback when hardware D3D11 is unavailable (e.g., headless CI).
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|e| format!("D3D11CreateDevice WARP fallback failed: {e}"))?;
        }
    }

    let device = device.ok_or_else(|| "D3D11CreateDevice returned null device".to_string())?;
    let context = context.ok_or_else(|| "D3D11CreateDevice returned null context".to_string())?;
    if let Ok(mt) = device.cast::<ID3D11Multithread>() {
        // SAFETY: Enables internal D3D11 mutex lock for free-threaded WGC / MF / DXGI sharing.
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }
    }
    Ok((device, context))
}

fn create_winrt_d3d11_device(device: &ID3D11Device) -> Result<IDirect3DDevice, String> {
    let dxgi_device: IDXGIDevice = device
        .cast()
        .map_err(|e| format!("cast ID3D11Device to IDXGIDevice: {e}"))?;
    // SAFETY: Interop factory wrapping our DXGI device into WinRT `IDirect3DDevice`.
    let inspectable: IInspectable =
        unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }
            .map_err(|e| format!("CreateDirect3D11DeviceFromDXGIDevice: {e}"))?;
    inspectable
        .cast::<IDirect3DDevice>()
        .map_err(|e| format!("cast IInspectable to IDirect3DDevice: {e}"))
}

pub(crate) fn create_bgra_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D, String> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width.max(1),
        Height: height.max(1),
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex = None;
    // SAFETY: Creates a GPU default BGRA texture with valid descriptor.
    unsafe { device.CreateTexture2D(&raw const desc, None, Some(&mut tex)) }
        .map_err(|e| format!("CreateTexture2D BGRA ({width}x{height}): {e}"))?;
    tex.ok_or_else(|| "CreateTexture2D BGRA returned None".into())
}

#[derive(Clone, Copy)]
enum CaptureSource {
    Window(HWND),
    Monitor { rect: RECT },
}

/// While Windows animates a window being maximized or restored it captures nothing but transparent
/// pixels, for about a third of a second. Those frames are dropped, so the picture before stays.
struct BlankWatch {
    zoomed: bool,
    until: Instant,
}

impl BlankWatch {
    /// How long after a change frames are looked at, and the longest a blank picture is held back.
    const WINDOW: Duration = Duration::from_millis(1500);

    fn new() -> Self {
        Self {
            zoomed: false,
            until: Instant::now() + Self::WINDOW,
        }
    }

    /// Whether a frame taken now has to be looked at.
    fn check(&mut self, zoomed: bool, resized: bool, now: Instant) -> bool {
        if resized || zoomed != self.zoomed {
            self.zoomed = zoomed;
            self.until = now + Self::WINDOW;
        }
        now < self.until
    }
}

/// Captures frames from a single target `HWND` or `HMONITOR` via `Windows.Graphics.Capture` or GDI fallback.
pub struct WgcWindowCapture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    source: CaptureSource,
    frame_pool: Option<Direct3D11CaptureFramePool>,
    session: Option<GraphicsCaptureSession>,
    winrt_device: Option<IDirect3DDevice>,
    pool_size: SizeInt32,
    closed: Arc<AtomicBool>,
    frame_ready: Arc<(Mutex<bool>, Condvar)>,
    reusable_tex: Option<(u32, u32, ID3D11Texture2D)>,
    /// What changed since the last [`Self::take_dirty_regions`] as `(left, top, width, height)`;
    /// `None` when it is not known.
    dirty: Option<Vec<(i32, i32, i32, i32)>>,
    read_stage: Option<(u32, u32, ID3D11Texture2D)>,
    blank: BlankWatch,
    /// Kept alive so the `Closed` subscription keeps firing.
    _item: Option<GraphicsCaptureItem>,
}

impl WgcWindowCapture {
    /// Opens a per-window capture session for `hwnd_raw`.
    pub fn open(hwnd_raw: u64) -> Result<Self, String> {
        ensure_winrt_mta();
        let hwnd = HWND(hwnd_raw as *mut _);
        // SAFETY: `IsWindow` validates `hwnd` safely.
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            return Err("target window handle is no longer valid".into());
        }

        let (device, context) = create_d3d11_device()?;
        let closed = Arc::new(AtomicBool::new(false));
        let frame_ready = Arc::new((Mutex::new(false), Condvar::new()));

        match Self::try_init_wgc_window(
            &device,
            hwnd,
            Arc::clone(&closed),
            Arc::clone(&frame_ready),
        ) {
            Ok((item, winrt_device, frame_pool, session, pool_size)) => Ok(Self {
                _item: Some(item),
                device,
                context,
                source: CaptureSource::Window(hwnd),
                frame_pool: Some(frame_pool),
                session: Some(session),
                winrt_device: Some(winrt_device),
                pool_size,
                closed,
                frame_ready,
                reusable_tex: None,
                dirty: None,
                read_stage: None,
                blank: BlankWatch::new(),
            }),
            Err(err) => {
                tracing::warn!(%err, hwnd = hwnd_raw, "WGC CreateForWindow unavailable; using PrintWindow fallback");
                Ok(Self {
                    device,
                    context,
                    source: CaptureSource::Window(hwnd),
                    frame_pool: None,
                    _item: None,
                    session: None,
                    winrt_device: None,
                    pool_size: SizeInt32 {
                        Width: 0,
                        Height: 0,
                    },
                    closed,
                    frame_ready,
                    reusable_tex: None,
                    dirty: None,
                    read_stage: None,
                    blank: BlankWatch::new(),
                })
            }
        }
    }

    /// Opens a per-monitor GPU capture session (`CreateForMonitor`) with hardware cursor composited.
    pub fn open_monitor(monitor_id: &str) -> Result<Self, String> {
        ensure_winrt_mta();
        let entries = enumerate_monitors_with_handles();
        let chosen = if monitor_id.trim().is_empty() {
            entries
                .iter()
                .find(|e| e.info.is_virtual)
                .or_else(|| entries.iter().find(|e| !e.info.is_primary))
                .or_else(|| entries.first())
        } else {
            entries
                .iter()
                .find(|e| e.info.monitor_id.eq_ignore_ascii_case(monitor_id.trim()))
        }
        .ok_or_else(|| format!("display output '{monitor_id}' not found"))?;

        let hmonitor = chosen.hmonitor;
        let mon_rect = chosen.rect;
        let (device, context) = create_d3d11_device()?;
        let closed = Arc::new(AtomicBool::new(false));
        let frame_ready = Arc::new((Mutex::new(false), Condvar::new()));

        match Self::try_init_wgc_monitor(
            &device,
            hmonitor,
            Arc::clone(&closed),
            Arc::clone(&frame_ready),
        ) {
            Ok((item, winrt_device, frame_pool, session, pool_size)) => Ok(Self {
                _item: Some(item),
                device,
                context,
                source: CaptureSource::Monitor { rect: mon_rect },
                frame_pool: Some(frame_pool),
                session: Some(session),
                winrt_device: Some(winrt_device),
                pool_size,
                closed,
                frame_ready,
                reusable_tex: None,
                dirty: None,
                read_stage: None,
                blank: BlankWatch::new(),
            }),
            Err(err) => {
                tracing::warn!(%err, monitor = %chosen.info.monitor_id, "WGC CreateForMonitor unavailable; using BitBlt desktop fallback");
                Ok(Self {
                    device,
                    context,
                    source: CaptureSource::Monitor { rect: mon_rect },
                    frame_pool: None,
                    _item: None,
                    session: None,
                    winrt_device: None,
                    pool_size: SizeInt32 {
                        Width: 0,
                        Height: 0,
                    },
                    closed,
                    frame_ready,
                    reusable_tex: None,
                    dirty: None,
                    read_stage: None,
                    blank: BlankWatch::new(),
                })
            }
        }
    }

    fn try_init_wgc_window(
        device: &ID3D11Device,
        hwnd: HWND,
        closed: Arc<AtomicBool>,
        frame_ready: Arc<(Mutex<bool>, Condvar)>,
    ) -> Result<
        (
            GraphicsCaptureItem,
            IDirect3DDevice,
            Direct3D11CaptureFramePool,
            GraphicsCaptureSession,
            SizeInt32,
        ),
        String,
    > {
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(|e| format!("IGraphicsCaptureItemInterop factory: {e}"))?;
        // SAFETY: Creates a WinRT `GraphicsCaptureItem` scoped exclusively to `hwnd`.
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd) }
            .map_err(|e| format!("CreateForWindow: {e}"))?;
        Self::try_init_wgc_item(device, item, false, closed, frame_ready)
    }

    fn try_init_wgc_monitor(
        device: &ID3D11Device,
        hmonitor: HMONITOR,
        closed: Arc<AtomicBool>,
        frame_ready: Arc<(Mutex<bool>, Condvar)>,
    ) -> Result<
        (
            GraphicsCaptureItem,
            IDirect3DDevice,
            Direct3D11CaptureFramePool,
            GraphicsCaptureSession,
            SizeInt32,
        ),
        String,
    > {
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(|e| format!("IGraphicsCaptureItemInterop factory: {e}"))?;
        // SAFETY: Creates a WinRT `GraphicsCaptureItem` scoped to `hmonitor`.
        let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(hmonitor) }
            .map_err(|e| format!("CreateForMonitor: {e}"))?;
        Self::try_init_wgc_item(device, item, true, closed, frame_ready)
    }

    fn try_init_wgc_item(
        device: &ID3D11Device,
        item: GraphicsCaptureItem,
        capture_cursor: bool,
        closed: Arc<AtomicBool>,
        frame_ready: Arc<(Mutex<bool>, Condvar)>,
    ) -> Result<
        (
            GraphicsCaptureItem,
            IDirect3DDevice,
            Direct3D11CaptureFramePool,
            GraphicsCaptureSession,
            SizeInt32,
        ),
        String,
    > {
        let mut size = item
            .Size()
            .map_err(|e| format!("GraphicsCaptureItem::Size: {e}"))?;
        if size.Width <= 0 || size.Height <= 0 {
            size = SizeInt32 {
                Width: 640,
                Height: 480,
            };
        }

        let winrt_device = create_winrt_d3d11_device(device)?;
        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )
        .map_err(|e| format!("Direct3D11CaptureFramePool::CreateFreeThreaded: {e}"))?;

        let closed_clone = Arc::clone(&closed);
        let ready_closed = Arc::clone(&frame_ready);
        let closed_handler =
            TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
                closed_clone.store(true, Ordering::Release);
                let (lock, cvar) = &*ready_closed;
                if let Ok(mut g) = lock.lock() {
                    *g = true;
                }
                cvar.notify_all();
                Ok(())
            });
        let _ = item.Closed(&closed_handler);

        let ready_clone = Arc::clone(&frame_ready);
        let arrived_handler =
            TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |_, _| {
                let (lock, cvar) = &*ready_clone;
                if let Ok(mut g) = lock.lock() {
                    *g = true;
                }
                cvar.notify_one();
                Ok(())
            });
        frame_pool
            .FrameArrived(&arrived_handler)
            .map_err(|e| format!("FramePool::FrameArrived: {e}"))?;

        let session = frame_pool
            .CreateCaptureSession(&item)
            .map_err(|e| format!("CreateCaptureSession: {e}"))?;
        // Suppress yellow capture border on Windows 11 Build 22000+ (best effort).
        let _ = session.SetIsBorderRequired(false);
        let _ = session.SetIsCursorCaptureEnabled(capture_cursor);
        // Menus and drop-downs are separate windows. Windows 11 24H2 can include them; older
        // builds stream the app without them.
        let _ = session.SetIncludeSecondaryWindows(true);
        // Windows 11 24H2 tells what changed in each frame, which lets still parts of the window
        // be sent without loss. The whole frame is still drawn.
        let _ = session.SetDirtyRegionMode(GraphicsCaptureDirtyRegionMode::ReportOnly);
        session
            .StartCapture()
            .map_err(|e| format!("GraphicsCaptureSession::StartCapture: {e}"))?;

        Ok((item, winrt_device, frame_pool, session, size))
    }

    pub fn d3d11_device(&self) -> &ID3D11Device {
        &self.device
    }

    pub fn d3d11_context(&self) -> &ID3D11DeviceContext {
        &self.context
    }

    pub fn is_closed(&self) -> bool {
        if self.closed.load(Ordering::Acquire) {
            return true;
        }
        match self.source {
            // SAFETY: Validates target HWND existence cleanly.
            CaptureSource::Window(hwnd) => !unsafe { IsWindow(Some(hwnd)) }.as_bool(),
            CaptureSource::Monitor { .. } => false,
        }
    }

    /// Acquires the newest available frame (`Ok(None)` on timeout or minimized window).
    pub fn wait_and_acquire_frame(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<(ID3D11Texture2D, u32, u32)>, String> {
        if self.is_closed() {
            return Err("streamed target closed".into());
        }
        if let CaptureSource::Window(hwnd) = self.source {
            // SAFETY: Queries iconic state of target HWND.
            if unsafe { IsIconic(hwnd) }.as_bool() {
                std::thread::sleep(timeout.min(Duration::from_millis(25)));
                return Ok(None);
            }
        }

        if let Some(pool) = self.frame_pool.clone() {
            let mut latest = None;
            while let Ok(frame) = pool.TryGetNextFrame() {
                self.note_dirty(&frame);
                latest = Some(frame);
            }
            if latest.is_none() {
                let (lock, cvar) = &*self.frame_ready;
                if let Ok(mut guard) = lock.lock() {
                    if !*guard {
                        let (g, _) = cvar
                            .wait_timeout(guard, timeout)
                            .unwrap_or_else(|e| e.into_inner());
                        guard = g;
                    }
                    *guard = false;
                }
                if self.is_closed() {
                    return Err("streamed target window was closed".into());
                }
                while let Ok(frame) = pool.TryGetNextFrame() {
                    self.note_dirty(&frame);
                    latest = Some(frame);
                }
            }

            let Some(frame) = latest else {
                return Ok(None);
            };
            let content_size = frame.ContentSize().unwrap_or(self.pool_size);
            let resized = content_size.Width != self.pool_size.Width
                || content_size.Height != self.pool_size.Height;
            if content_size.Width > 0
                && content_size.Height > 0
                && resized
                && let Some(winrt_dev) = &self.winrt_device
            {
                self.pool_size = content_size;
                self.dirty = None;
                let _ = pool.Recreate(
                    winrt_dev,
                    DirectXPixelFormat::B8G8R8A8UIntNormalized,
                    2,
                    content_size,
                );
            }

            let surface = frame
                .Surface()
                .map_err(|e| format!("frame.Surface(): {e}"))?;
            let access: IDirect3DDxgiInterfaceAccess = surface
                .cast()
                .map_err(|e| format!("cast surface to IDirect3DDxgiInterfaceAccess: {e}"))?;
            // SAFETY: Retrieves underlying `ID3D11Texture2D` from the WinRT surface.
            let src_tex: ID3D11Texture2D = unsafe { access.GetInterface() }
                .map_err(|e| format!("IDirect3DDxgiInterfaceAccess::GetInterface: {e}"))?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            // SAFETY: Populates texture dimensions.
            unsafe { src_tex.GetDesc(&raw mut desc) };
            let w = (content_size.Width as u32).min(desc.Width).max(1);
            let h = (content_size.Height as u32).min(desc.Height).max(1);

            if let CaptureSource::Window(hwnd) = self.source {
                // SAFETY: Reads the state of the window; false for a closed one.
                let zoomed = unsafe { IsZoomed(hwnd) }.as_bool();
                if self.blank.check(zoomed, resized, Instant::now())
                    && self.is_blank(&src_tex, w, h)
                {
                    self.dirty = None;
                    return Ok(None);
                }
            }

            let out_tex = self.ensure_reusable_texture(desc.Width, desc.Height)?;
            // SAFETY: Copies captured surface so the WGC pool buffer frees immediately.
            unsafe {
                self.context.CopyResource(&out_tex, &src_tex);
            }
            drop(frame);
            return Ok(Some((out_tex, w, h)));
        }

        // GDI fallback (`PrintWindow` for windows, `BitBlt` for monitor rects) when WGC is unavailable.
        std::thread::sleep(Duration::from_millis(16));
        self.dirty = None;
        match self.source {
            CaptureSource::Window(hwnd) => self.capture_via_print_window(hwnd),
            CaptureSource::Monitor { rect } => self.capture_monitor_bitblt(rect),
        }
    }

    /// Whether `tex` holds only transparent black, judged by a few rows across the picture.
    fn is_blank(&mut self, tex: &ID3D11Texture2D, w: u32, h: u32) -> bool {
        [h / 4, h / 2, h * 3 / 4].into_iter().all(|y| {
            self.read_bgra_region(tex, (0, y, w, 1))
                .is_ok_and(|row| row.iter().all(|b| *b == 0))
        })
    }

    fn note_dirty(&mut self, frame: &Direct3D11CaptureFrame) {
        let rects = frame.DirtyRegions().ok().and_then(|list| {
            let n = list.Size().ok()?;
            (0..n)
                .map(|i| list.GetAt(i).ok().map(|r| (r.X, r.Y, r.Width, r.Height)))
                .collect::<Option<Vec<_>>>()
        });
        match (rects, &mut self.dirty) {
            (Some(rects), Some(acc)) => acc.extend(rects),
            _ => self.dirty = None,
        }
    }

    /// What changed in the frames handed out since the last call; `None` when it is not known,
    /// which means everything may have changed.
    pub fn take_dirty_regions(&mut self) -> Option<Vec<(i32, i32, i32, i32)>> {
        self.dirty.replace(Vec::new())
    }

    /// Reads `(x, y, w, h)` of a BGRA texture into tightly packed rows.
    pub fn read_bgra_region(
        &mut self,
        tex: &ID3D11Texture2D,
        rect: (u32, u32, u32, u32),
    ) -> Result<Vec<u8>, String> {
        let (x, y, w, h) = rect;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: Reads texture size.
        unsafe { tex.GetDesc(&raw mut desc) };
        if x + w > desc.Width || y + h > desc.Height || w == 0 || h == 0 {
            return Err("region is outside the frame".into());
        }
        let stage = match &self.read_stage {
            Some((sw, sh, t)) if *sw == desc.Width && *sh == desc.Height => t.clone(),
            _ => {
                let stage_desc = D3D11_TEXTURE2D_DESC {
                    Width: desc.Width,
                    Height: desc.Height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut t = None;
                // SAFETY: Creates a CPU-readable texture the size of the frame.
                unsafe {
                    self.device
                        .CreateTexture2D(&raw const stage_desc, None, Some(&raw mut t))
                }
                .map_err(|e| format!("CreateTexture2D staging: {e}"))?;
                let t = t.ok_or("CreateTexture2D staging returned nothing")?;
                self.read_stage = Some((desc.Width, desc.Height, t.clone()));
                t
            }
        };
        let region = D3D11_BOX {
            left: x,
            top: y,
            front: 0,
            right: x + w,
            bottom: y + h,
            back: 1,
        };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: Copies the region to the same place of the staging texture and maps it.
        unsafe {
            self.context
                .CopySubresourceRegion(&stage, 0, x, y, 0, tex, 0, Some(&raw const region));
            self.context
                .Map(&stage, 0, D3D11_MAP_READ, 0, Some(&raw mut mapped))
                .map_err(|e| format!("Map staging: {e}"))?;
        }
        let pitch = mapped.RowPitch as usize;
        let mut out = Vec::with_capacity((w * h * 4) as usize);
        for row in y..y + h {
            let start = row as usize * pitch + x as usize * 4;
            // SAFETY: The row lies inside the mapped texture, which is `pitch` bytes per row.
            let line = unsafe {
                std::slice::from_raw_parts(mapped.pData.cast::<u8>().add(start), w as usize * 4)
            };
            out.extend_from_slice(line);
        }
        // SAFETY: Balances `Map`.
        unsafe { self.context.Unmap(&stage, 0) };
        Ok(out)
    }

    fn ensure_reusable_texture(
        &mut self,
        width: u32,
        height: u32,
    ) -> Result<ID3D11Texture2D, String> {
        if let Some((cw, ch, tex)) = &self.reusable_tex
            && *cw == width
            && *ch == height
        {
            return Ok(tex.clone());
        }
        let tex = create_bgra_texture(&self.device, width, height)?;
        self.reusable_tex = Some((width, height, tex.clone()));
        Ok(tex)
    }

    fn capture_dib_via_gdi<F>(
        &mut self,
        w: u32,
        h: u32,
        draw_fn: F,
    ) -> Result<Option<(ID3D11Texture2D, u32, u32)>, String>
    where
        F: FnOnce(HDC) -> bool,
    {
        if w < 8 || h < 8 {
            return Ok(None);
        }
        // SAFETY: Offscreen 32bpp DIB capturing target source contents.
        let mem_dc = unsafe { CreateCompatibleDC(None) };
        if mem_dc.is_invalid() {
            return Ok(None);
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        // SAFETY: Allocates top-down BGRA DIB section owned until `DeleteObject`.
        let dib = unsafe {
            CreateDIBSection(
                Some(mem_dc),
                &raw const bmi,
                DIB_RGB_COLORS,
                &raw mut bits_ptr,
                None,
                0,
            )
        };
        let Ok(dib) = dib else {
            // SAFETY: Frees memory DC on failure.
            unsafe {
                let _ = DeleteDC(mem_dc);
            }
            return Ok(None);
        };
        if dib.is_invalid() || bits_ptr.is_null() {
            // SAFETY: Frees memory DC on failure.
            unsafe {
                let _ = DeleteDC(mem_dc);
            }
            return Ok(None);
        }

        // SAFETY: Selects DIB into DC, executes GDI capture callback, uploads pixels to GPU texture, cleans up.
        let ok = unsafe {
            let old = SelectObject(mem_dc, dib.into());
            let captured = draw_fn(mem_dc);
            let tex = if captured {
                let out_tex = self.ensure_reusable_texture(w, h)?;
                self.context
                    .UpdateSubresource(&out_tex, 0, None, bits_ptr, w * 4, w * h * 4);
                Some((out_tex, w, h))
            } else {
                None
            };
            let _ = SelectObject(mem_dc, old);
            let _ = DeleteObject(dib.into());
            let _ = DeleteDC(mem_dc);
            tex
        };
        Ok(ok)
    }

    fn capture_via_print_window(
        &mut self,
        hwnd: HWND,
    ) -> Result<Option<(ID3D11Texture2D, u32, u32)>, String> {
        let mut rect = RECT::default();
        // SAFETY: Queries target window bounding rect.
        let got_rect = unsafe { GetClientRect(hwnd, &raw mut rect).is_ok() }
            || unsafe { GetWindowRect(hwnd, &raw mut rect).is_ok() };
        if !got_rect {
            return Ok(None);
        }
        let w = (rect.right - rect.left).max(0) as u32;
        let h = (rect.bottom - rect.top).max(0) as u32;
        self.capture_dib_via_gdi(w, h, |mem_dc| {
            // SAFETY: Captures window contents via `PrintWindow`.
            unsafe { PrintWindow(hwnd, mem_dc, PW_RENDERFULLCONTENT).as_bool() }
        })
    }

    fn capture_monitor_bitblt(
        &mut self,
        rect: RECT,
    ) -> Result<Option<(ID3D11Texture2D, u32, u32)>, String> {
        let w = (rect.right - rect.left).max(0) as u32;
        let h = (rect.bottom - rect.top).max(0) as u32;
        self.capture_dib_via_gdi(w, h, |mem_dc| {
            // SAFETY: Acquires screen DC, copies monitor rectangle, and releases screen DC cleanly.
            unsafe {
                let screen_dc = GetDC(None);
                if screen_dc.is_invalid() {
                    return false;
                }
                let ok = BitBlt(
                    mem_dc,
                    0,
                    0,
                    w as i32,
                    h as i32,
                    Some(screen_dc),
                    rect.left,
                    rect.top,
                    SRCCOPY,
                )
                .is_ok();
                let _ = ReleaseDC(None, screen_dc);
                ok
            }
        })
    }
}

impl Drop for WgcWindowCapture {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            let _ = session.Close();
        }
        if let Some(pool) = self.frame_pool.take() {
            let _ = pool.Close();
        }
    }
}
