//! Per-window GPU capture via `Windows.Graphics.Capture` (`WGC`) with `PrintWindow` fallback.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11CreateDevice, ID3D11Device,
    ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, SelectObject,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, GetWindowRect, IsIconic, IsWindow};
use windows::core::{IInspectable, Interface};

const PW_RENDERFULLCONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);

/// Initializes WinRT multithreaded apartment on the current thread safely.
pub fn ensure_winrt_mta() {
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

fn create_bgra_texture(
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

/// Captures frames from a single target `HWND` via `Windows.Graphics.Capture` or `PrintWindow`.
pub struct WgcWindowCapture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    target_hwnd: HWND,
    frame_pool: Option<Direct3D11CaptureFramePool>,
    session: Option<GraphicsCaptureSession>,
    winrt_device: Option<IDirect3DDevice>,
    pool_size: SizeInt32,
    closed: Arc<AtomicBool>,
    frame_ready: Arc<(Mutex<bool>, Condvar)>,
    reusable_tex: Option<(u32, u32, ID3D11Texture2D)>,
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

        match Self::try_init_wgc(&device, hwnd, Arc::clone(&closed), Arc::clone(&frame_ready)) {
            Ok((winrt_device, frame_pool, session, pool_size)) => Ok(Self {
                device,
                context,
                target_hwnd: hwnd,
                frame_pool: Some(frame_pool),
                session: Some(session),
                winrt_device: Some(winrt_device),
                pool_size,
                closed,
                frame_ready,
                reusable_tex: None,
            }),
            Err(err) => {
                tracing::warn!(%err, hwnd = hwnd_raw, "WGC CreateForWindow unavailable; using PrintWindow fallback");
                Ok(Self {
                    device,
                    context,
                    target_hwnd: hwnd,
                    frame_pool: None,
                    session: None,
                    winrt_device: None,
                    pool_size: SizeInt32 {
                        Width: 0,
                        Height: 0,
                    },
                    closed,
                    frame_ready,
                    reusable_tex: None,
                })
            }
        }
    }

    fn try_init_wgc(
        device: &ID3D11Device,
        hwnd: HWND,
        closed: Arc<AtomicBool>,
        frame_ready: Arc<(Mutex<bool>, Condvar)>,
    ) -> Result<
        (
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
        let _ = session.SetIsCursorCaptureEnabled(true);
        session
            .StartCapture()
            .map_err(|e| format!("GraphicsCaptureSession::StartCapture: {e}"))?;

        Ok((winrt_device, frame_pool, session, size))
    }

    pub fn d3d11_device(&self) -> &ID3D11Device {
        &self.device
    }

    pub fn d3d11_context(&self) -> &ID3D11DeviceContext {
        &self.context
    }

    pub fn is_closed(&self) -> bool {
        // SAFETY: Validates target HWND existence cleanly.
        self.closed.load(Ordering::Acquire)
            || !unsafe { IsWindow(Some(self.target_hwnd)) }.as_bool()
    }

    /// Acquires the newest available frame (`Ok(None)` on timeout or minimized window).
    pub fn wait_and_acquire_frame(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<(ID3D11Texture2D, u32, u32)>, String> {
        if self.is_closed() {
            return Err("streamed target window was closed".into());
        }
        // SAFETY: Queries iconic state of target HWND.
        if unsafe { IsIconic(self.target_hwnd) }.as_bool() {
            std::thread::sleep(timeout.min(Duration::from_millis(25)));
            return Ok(None);
        }

        if let Some(pool) = self.frame_pool.clone() {
            let mut latest = None;
            while let Ok(frame) = pool.TryGetNextFrame() {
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
                    latest = Some(frame);
                }
            }

            let Some(frame) = latest else {
                return Ok(None);
            };
            let content_size = frame.ContentSize().unwrap_or(self.pool_size);
            if content_size.Width > 0
                && content_size.Height > 0
                && (content_size.Width != self.pool_size.Width
                    || content_size.Height != self.pool_size.Height)
                && let Some(winrt_dev) = &self.winrt_device
            {
                self.pool_size = content_size;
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

            let out_tex = self.ensure_reusable_texture(desc.Width, desc.Height)?;
            // SAFETY: Copies captured surface so the WGC pool buffer frees immediately.
            unsafe {
                self.context.CopyResource(&out_tex, &src_tex);
            }
            drop(frame);
            return Ok(Some((out_tex, w, h)));
        }

        // `PrintWindow` software/GDI fallback for legacy HWNDs unsupported by WGC.
        std::thread::sleep(Duration::from_millis(16));
        self.capture_via_print_window()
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

    fn capture_via_print_window(&mut self) -> Result<Option<(ID3D11Texture2D, u32, u32)>, String> {
        let mut rect = RECT::default();
        // SAFETY: Queries target window bounding rect.
        let got_rect = unsafe { GetClientRect(self.target_hwnd, &raw mut rect).is_ok() }
            || unsafe { GetWindowRect(self.target_hwnd, &raw mut rect).is_ok() };
        if !got_rect {
            return Ok(None);
        }
        let w = (rect.right - rect.left).max(0) as u32;
        let h = (rect.bottom - rect.top).max(0) as u32;
        if w < 8 || h < 8 {
            return Ok(None);
        }

        // SAFETY: Offscreen 32bpp DIB capturing target window contents.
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

        // SAFETY: Selects DIB into DC, invokes `PrintWindow`, uploads pixels to GPU texture, cleans up.
        let ok = unsafe {
            let old = SelectObject(mem_dc, dib.into());
            let printed = PrintWindow(self.target_hwnd, mem_dc, PW_RENDERFULLCONTENT).as_bool();
            let tex = if printed {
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
