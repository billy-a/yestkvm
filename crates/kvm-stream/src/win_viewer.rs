//! Native Win32 + DXGI SwapChain1 hardware stream viewer window with aspect-ratio
//! letterboxing, borderless fullscreen (`F11` / `Alt+Enter`), and FPS Game Mouse Lock
//! (`Ctrl+Alt+G` using `ClipCursor` + mouse-only Raw Input).

use crate::refine::{TileCanvas, TileStamp};
use crate::win_capture::{create_bgra_texture, create_d3d11_device, ensure_winrt_mta};
use crate::win_codec::{D3D11VideoColorConverter, DecodedVideoFrame, create_dxgi_device_manager};
use crate::{
    StreamInputEvent, StreamSpawnMode, ViewerIcon, align_and_clamp_dimensions, clamp_to_viewport,
    compute_letterbox_viewport, map_client_point_to_norm,
};
use kvm_core::{ARROW_CURSOR, MAX_CURSOR_SIZE, SYSTEM_CURSORS, StreamCursor};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::Instant;
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11DeviceContext, ID3D11RenderTargetView,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
    IDXGIDevice, IDXGIFactory2, IDXGISwapChain1,
};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, CreateBitmap, CreateSolidBrush, DeleteObject, GetMonitorInfoW, HBRUSH,
    InvalidateRect, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, MonitorFromWindow,
    ScreenToClient,
};
use windows::Win32::Media::MediaFoundation::IMFDXGIDeviceManager;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetCapture, GetKeyState, ReleaseCapture, SetCapture, SetFocus, VK_CONTROL, VK_ESCAPE, VK_F4,
    VK_F11, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_RCONTROL, VK_RETURN, VK_RMENU,
    VK_RSHIFT, VK_RWIN, VK_SHIFT, VK_SPACE, VK_TAB,
};
use windows::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT, RIDEV_REMOVE,
    RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, ClipCursor, CreateIconIndirect, CreateWindowExW, DefWindowProcW,
    DestroyCursor, DestroyWindow, DispatchMessageW, GWL_STYLE, GetClientRect, GetCursorPos,
    GetMessageW, GetSystemMetrics, GetWindowLongPtrW, GetWindowLongPtrW as GetWinLong,
    GetWindowPlacement, GetWindowRect, HCURSOR, HTCLIENT, HWND_TOP, ICONINFO, KillTimer,
    LoadCursorW, PostMessageW, PostQuitMessage, RegisterClassW, SIZE_MINIMIZED, SM_CXSCREEN,
    SM_CYSCREEN, SW_HIDE, SW_SHOWNORMAL, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetCursor, SetForegroundWindow,
    SetTimer, SetWindowLongPtrW, SetWindowPlacement, SetWindowPos, SetWindowTextW, ShowCursor,
    ShowWindow, TranslateMessage, WINDOW_EX_STYLE, WINDOWPLACEMENT, WM_ACTIVATE, WM_APP,
    WM_CAPTURECHANGED, WM_CLOSE, WM_DESTROY, WM_INPUT, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WM_SETFOCUS, WM_SIZE, WM_SYSKEYDOWN,
    WM_SYSKEYUP, WM_TIMER, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSW, WS_MAXIMIZE,
    WS_OVERLAPPEDWINDOW, WS_POPUP, WS_VISIBLE, WindowFromPoint, XBUTTON1,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, HICON, ICON_BIG, ICON_SMALL, SendMessageW, WM_SETICON,
};
use windows::core::{GUID, Interface, PCWSTR, w};

const WM_APP_EXIT_FULLSCREEN: u32 = WM_APP + 3;
const WM_APP_UPDATE_TITLE: u32 = WM_APP + 41;
const WM_APP_FINISH_DRAG_FOLLOW: u32 = WM_APP + 42;
const WM_APP_CURSOR: u32 = WM_APP + 43;
const WM_APP_ICONS: u32 = WM_APP + 44;

/// `System.AppUserModel.*` properties: 5 is the taskbar group, 9 turns off pinning.
const fn app_model_key(pid: u32) -> PROPERTYKEY {
    PROPERTYKEY {
        fmtid: GUID::from_u128(0x9F4C2855_9F79_4B39_A8D0_E1D42DE1D5F3),
        pid,
    }
}
const DRAG_FOLLOW_TIMER_ID: usize = 7;
const RESIZE_TIMER_ID: usize = 8;
const MOVE_THROTTLE_MS: u64 = 8;
const VK_G_KEY: u16 = b'G' as u16;
const VK_D_KEY: u16 = b'D' as u16;
const COLOR_LETTERBOX_DARK: [f32; 4] = [0.063, 0.078, 0.086, 1.0];

fn to_wide_null(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

struct SwapChainState {
    client_w: u32,
    client_h: u32,
    video_w: u32,
    video_h: u32,
    swap_chain: IDXGISwapChain1,
    rtv: Option<ID3D11RenderTargetView>,
}

/// Thread-safe wrapper around `IMFDXGIDeviceManager`, which Windows Media Foundation documents
/// as free-threaded when backed by a multithread-protected D3D11 device.
#[derive(Clone)]
pub struct SendD3dManager(pub IMFDXGIDeviceManager);

// SAFETY: `IMFDXGIDeviceManager` uses internal locking (`LockDevice`/`UnlockDevice`) across threads,
// and our backing `ID3D11Device` has `ID3D11Multithread::SetMultithreadProtected(true)` enabled.
unsafe impl Send for SendD3dManager {}
// SAFETY: Same thread-safety guarantee for shared references.
unsafe impl Sync for SendD3dManager {}

impl SendD3dManager {
    pub fn as_ref(&self) -> &IMFDXGIDeviceManager {
        &self.0
    }
}

/// Cursor shown over the video. Created and freed on the viewer's thread.
struct ViewerCursor {
    handle: HCURSOR,
    /// False for standard cursors, which belong to Windows.
    owned: bool,
}

impl ViewerCursor {
    fn new(cursor: &StreamCursor) -> Self {
        let standard = |id: u16| Self {
            // SAFETY: Loads a shared standard cursor; nothing to free.
            handle: unsafe { LoadCursorW(None, PCWSTR(id as usize as *const u16)) }
                .unwrap_or_default(),
            owned: false,
        };
        match cursor {
            StreamCursor::Hidden => Self {
                handle: HCURSOR::default(),
                owned: false,
            },
            StreamCursor::System(id) if SYSTEM_CURSORS.contains(id) => standard(*id),
            StreamCursor::System(_) => standard(ARROW_CURSOR),
            StreamCursor::Image {
                width,
                height,
                hot_x,
                hot_y,
                bgra,
            } => cursor_from_pixels(*width, *height, (*hot_x, *hot_y), bgra).map_or_else(
                || standard(ARROW_CURSOR),
                |handle| Self {
                    handle,
                    owned: true,
                },
            ),
        }
    }
}

impl Drop for ViewerCursor {
    fn drop(&mut self) {
        if self.owned {
            // SAFETY: Created by `cursor_from_pixels` and replaced before it is dropped.
            unsafe {
                let _ = DestroyCursor(self.handle);
            }
        }
    }
}

// SAFETY: Cursor handles are valid on every thread of the process.
unsafe impl Send for ViewerCursor {}

/// The size comes from the peer, so it is checked against the pixels before Windows reads them.
fn cursor_from_pixels(width: u16, height: u16, hot: (u16, u16), bgra: &[u8]) -> Option<HCURSOR> {
    image_from_pixels(width, height, Some(hot), bgra).map(|i| HCURSOR(i.0))
}

/// Makes a cursor when given a hotspot, otherwise an icon.
fn image_from_pixels(
    width: u16,
    height: u16,
    hot: Option<(u16, u16)>,
    bgra: &[u8],
) -> Option<HICON> {
    let (w, h) = (usize::from(width), usize::from(height));
    if w == 0
        || h == 0
        || width > MAX_CURSOR_SIZE
        || height > MAX_CURSOR_SIZE
        || bgra.len() != w * h * 4
    {
        return None;
    }
    // Rows of a one bit bitmap are padded to 16 bits.
    let mask_bits = vec![0u8; w.div_ceil(16) * 2 * h];
    // SAFETY: Both buffers cover the given dimensions. `CreateIconIndirect` copies the bitmaps.
    unsafe {
        let color = CreateBitmap(
            i32::from(width),
            i32::from(height),
            1,
            32,
            Some(bgra.as_ptr().cast()),
        );
        let mask = CreateBitmap(
            i32::from(width),
            i32::from(height),
            1,
            1,
            Some(mask_bits.as_ptr().cast()),
        );
        let info = ICONINFO {
            fIcon: hot.is_none().into(),
            xHotspot: hot.map_or(0, |h| u32::from(h.0.min(width - 1))),
            yHotspot: hot.map_or(0, |h| u32::from(h.1.min(height - 1))),
            hbmMask: mask,
            hbmColor: color,
        };
        let icon = CreateIconIndirect(&raw const info);
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        icon.ok()
    }
}

struct OwnedIcon(HICON);

impl Drop for OwnedIcon {
    fn drop(&mut self) {
        // SAFETY: Made by `image_from_pixels`, and the window no longer uses it.
        unsafe {
            let _ = DestroyIcon(self.0);
        }
    }
}

// SAFETY: Icon handles are valid on every thread of the process.
unsafe impl Send for OwnedIcon {}

/// Gives the window its own taskbar button, so its icon is shown instead of the program's.
fn separate_taskbar_button(hwnd: HWND) -> windows::core::Result<()> {
    let id = format!("YestKVM.Stream.{:x}", hwnd.0 as usize);
    // SAFETY: COM is initialized on the viewer's thread.
    unsafe {
        let store: IPropertyStore = SHGetPropertyStoreForWindow(hwnd)?;
        // A pinned copy would start the daemon, not the streamed app. Must be set before the ID.
        store.SetValue(&app_model_key(9), &PROPVARIANT::from(true))?;
        store.SetValue(&app_model_key(5), &PROPVARIANT::from(id.as_str()))
    }
}

/// Windows asks for window properties to be cleared before the window goes away.
fn clear_taskbar_button(hwnd: HWND) {
    // SAFETY: Same thread and window as `separate_taskbar_button`.
    unsafe {
        if let Ok(store) = SHGetPropertyStoreForWindow::<IPropertyStore>(hwnd) {
            for pid in [5, 9] {
                let _ = store.SetValue(&app_model_key(pid), &PROPVARIANT::default());
            }
        }
    }
}

type PendingIcons = Arc<Mutex<Option<(ViewerIcon, ViewerIcon)>>>;

struct ViewerShared {
    icons: Mutex<Vec<OwnedIcon>>,
    /// Taskbar and title bar icons, until the viewer's thread picks them up.
    pending_icons: PendingIcons,
    cursor: Mutex<ViewerCursor>,
    /// Newest cursor from the peer, until the viewer's thread picks it up.
    pending_cursor: Arc<Mutex<Option<StreamCursor>>>,
    input_tx: flume::Sender<StreamInputEvent>,
    closed: Arc<AtomicBool>,
    game_locked: Arc<AtomicBool>,
    follow_drag: Arc<AtomicBool>,
    is_display: bool,
    fullscreen: AtomicBool,
    cursor_hidden_count: std::sync::atomic::AtomicI32,
    opened_at: Instant,
    last_move_sent_ms: AtomicU64,
    /// Bitmask of mouse buttons currently held inside the viewer.
    held_buttons: AtomicU32,
    saved_placement: Mutex<Option<WINDOWPLACEMENT>>,
    pending_title: Mutex<String>,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    swap: Mutex<SwapChainState>,
    /// Lock after `swap` when both are needed.
    exact: Mutex<ExactLayer>,
}

/// Exact pixels of still tiles, drawn over the video while it is shown pixel for pixel.
#[derive(Default)]
struct ExactLayer {
    canvas: Option<TileCanvas>,
    tiles: Option<ID3D11Texture2D>,
    /// The video as last drawn pixel for pixel, so new tiles can be drawn without a new video
    /// frame, and where it went in the window.
    base: Option<ID3D11Texture2D>,
    base_at: Option<(i32, i32, i32, i32)>,
}

impl ExactLayer {
    fn canvas_for(&mut self, width: u32, height: u32) -> &mut TileCanvas {
        let same = self
            .canvas
            .as_ref()
            .is_some_and(|c| c.grid().width == width && c.grid().height == height);
        if !same {
            *self = Self::default();
        }
        self.canvas
            .get_or_insert_with(|| TileCanvas::new(width, height))
    }

    /// Copies the exact tiles onto `backbuf`, with the picture at `(x, y)`.
    fn overlay(&self, context: &ID3D11DeviceContext, backbuf: &ID3D11Texture2D, x: i32, y: i32) {
        let (Some(canvas), Some(tiles)) = (&self.canvas, &self.tiles) else {
            return;
        };
        for (tx, ty, tw, th) in canvas.exact_rects() {
            let from = D3D11_BOX {
                left: tx,
                top: ty,
                front: 0,
                right: tx + tw,
                bottom: ty + th,
                back: 1,
            };
            // SAFETY: Both textures are BGRA and the tile lies inside the picture, which fits
            // the back buffer at `(x, y)`.
            unsafe {
                context.CopySubresourceRegion(
                    backbuf,
                    0,
                    x as u32 + tx,
                    y as u32 + ty,
                    0,
                    tiles,
                    0,
                    Some(&raw const from),
                );
            }
        }
    }

    /// Keeps the video just drawn at `viewport` and draws the exact tiles over it, when the
    /// video is shown pixel for pixel.
    fn draw_over_video(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        backbuf: &ID3D11Texture2D,
        viewport: (i32, i32, i32, i32),
        video: (u32, u32),
    ) {
        self.base_at = None;
        let Some(canvas) = &self.canvas else {
            return;
        };
        let (vx, vy, vw, vh) = viewport;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: Reads the back buffer size.
        unsafe { backbuf.GetDesc(&raw mut desc) };
        let one_to_one = (vw as u32, vh as u32) == video
            && (canvas.grid().width, canvas.grid().height) == video
            && vx >= 0
            && vy >= 0
            && vx as u32 + video.0 <= desc.Width
            && vy as u32 + video.1 <= desc.Height;
        if !one_to_one {
            return;
        }
        if self.base.is_none() {
            self.base = create_bgra_texture(device, video.0, video.1).ok();
        }
        let Some(base) = &self.base else {
            return;
        };
        let from = D3D11_BOX {
            left: vx as u32,
            top: vy as u32,
            front: 0,
            right: vx as u32 + video.0,
            bottom: vy as u32 + video.1,
            back: 1,
        };
        // SAFETY: Same format and the box lies inside the back buffer.
        unsafe {
            context.CopySubresourceRegion(base, 0, 0, 0, 0, backbuf, 0, Some(&raw const from))
        };
        self.base_at = Some(viewport);
        self.overlay(context, backbuf, vx, vy);
    }
}

/// Lets another thread hand decoded exact tiles to a viewer.
#[derive(Clone)]
pub struct ExactTiles {
    shared: Arc<ViewerShared>,
}

impl ExactTiles {
    /// The video as last drawn with its exact tiles over it, as `(width, height, exact tiles,
    /// tightly packed BGRA)`; `None` while the video is not shown pixel for pixel.
    #[cfg(test)]
    #[allow(clippy::type_complexity)]
    pub(crate) fn composed(&self) -> Option<(u32, u32, Vec<(u32, u32, u32, u32)>, Vec<u8>)> {
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_USAGE_STAGING,
        };
        let shared = &self.shared;
        let layer = shared.exact.lock().ok()?;
        let canvas = layer.canvas.as_ref()?;
        let base = layer.base.as_ref()?;
        layer.base_at?;
        let (w, h) = (canvas.grid().width, canvas.grid().height);
        let out = create_bgra_texture(&shared.device, w, h).ok()?;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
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
        let mut stage = None;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: Test-only readback of textures owned by this viewer.
        unsafe {
            shared.context.CopyResource(&out, base);
            layer.overlay(&shared.context, &out, 0, 0);
            shared
                .device
                .CreateTexture2D(&raw const desc, None, Some(&raw mut stage))
                .ok()?;
            let stage = stage?;
            shared.context.CopyResource(&stage, &out);
            shared
                .context
                .Map(&stage, 0, D3D11_MAP_READ, 0, Some(&raw mut mapped))
                .ok()?;
            let mut bytes = Vec::with_capacity((w * h * 4) as usize);
            for row in 0..h as usize {
                let line = std::slice::from_raw_parts(
                    mapped
                        .pData
                        .cast::<u8>()
                        .add(row * mapped.RowPitch as usize),
                    w as usize * 4,
                );
                bytes.extend_from_slice(line);
            }
            shared.context.Unmap(&stage, 0);
            Some((w, h, canvas.exact_rects(), bytes))
        }
    }

    /// Shows the exact pixels of tiles `(index, generation, bgra)` of a `width` x `height`
    /// video, unless newer video replaced them already.
    pub fn show(&self, width: u32, height: u32, tiles: Vec<(u32, u32, Vec<u8>)>) {
        let shared = &self.shared;
        let Ok(swap) = shared.swap.lock() else {
            return;
        };
        let Ok(mut layer) = shared.exact.lock() else {
            return;
        };
        let Some(canvas) = layer.canvas.as_mut() else {
            return;
        };
        if (canvas.grid().width, canvas.grid().height) != (width, height) {
            return;
        }
        let grid = canvas.grid();
        let accepted: Vec<_> = tiles
            .into_iter()
            .filter(|(index, generation, _)| canvas.accept(*index, *generation))
            .collect();
        if accepted.is_empty() {
            return;
        }
        if layer.tiles.is_none() {
            layer.tiles = create_bgra_texture(&shared.device, width, height).ok();
        }
        let Some(tex) = &layer.tiles else {
            return;
        };
        for (index, _, bgra) in &accepted {
            let (x, y, w, h) = grid.rect(*index);
            if bgra.len() < (w * h * 4) as usize {
                continue;
            }
            let to = D3D11_BOX {
                left: x,
                top: y,
                front: 0,
                right: x + w,
                bottom: y + h,
                back: 1,
            };
            // SAFETY: `bgra` holds `w` x `h` tightly packed pixels for the box.
            unsafe {
                shared.context.UpdateSubresource(
                    tex,
                    0,
                    Some(&raw const to),
                    bgra.as_ptr().cast(),
                    w * 4,
                    0,
                );
            }
        }

        // Redraw the last video frame with the new tiles, if it still sits where it was drawn.
        let Some(at) = layer.base_at else {
            return;
        };
        let (Some(base), Some(rtv)) = (&layer.base, &swap.rtv) else {
            return;
        };
        let now_at = compute_letterbox_viewport(
            swap.client_w.max(64) as i32,
            swap.client_h.max(64) as i32,
            width,
            height,
        );
        if now_at != at {
            return;
        }
        // SAFETY: Back buffer 0 of the viewer's own swap chain.
        let Ok(backbuf) = (unsafe { swap.swap_chain.GetBuffer::<ID3D11Texture2D>(0) }) else {
            return;
        };
        // SAFETY: Same format; the picture fit the back buffer when `base` was taken, and the
        // window has not changed since.
        unsafe {
            shared
                .context
                .ClearRenderTargetView(rtv, &COLOR_LETTERBOX_DARK);
            shared.context.CopySubresourceRegion(
                &backbuf,
                0,
                at.0 as u32,
                at.1 as u32,
                0,
                base,
                0,
                None,
            );
        }
        layer.overlay(&shared.context, &backbuf, at.0, at.1);
        // SAFETY: Same present as for video frames.
        let _ = unsafe { swap.swap_chain.Present(0, DXGI_PRESENT(0)) };
    }
}

// SAFETY: `device` & `context` have `SetMultithreadProtected(true)` enabled on creation, and `swap`
// + `saved_placement` + `pending_title` are protected by Mutexes.
unsafe impl Send for ViewerShared {}
// SAFETY: Same synchronization guarantee across message loop and decoder threads.
unsafe impl Sync for ViewerShared {}

impl ViewerShared {
    fn current_viewport(&self) -> (i32, i32, i32, i32) {
        if let Ok(guard) = self.swap.lock() {
            compute_letterbox_viewport(
                guard.client_w as i32,
                guard.client_h as i32,
                guard.video_w,
                guard.video_h,
            )
        } else {
            (0, 0, 1, 1)
        }
    }

    fn emit_mouse_abs_immediate(&self, px: i32, py: i32) {
        let vp = self.current_viewport();
        let (px, py) = if self.held_buttons.load(Ordering::Acquire) != 0 {
            clamp_to_viewport(px, py, vp)
        } else {
            (px, py)
        };
        if let Some((u_norm, v_norm)) = map_client_point_to_norm(px, py, vp) {
            self.last_move_sent_ms.store(
                self.opened_at.elapsed().as_millis() as u64,
                Ordering::Release,
            );
            let _ = self
                .input_tx
                .send(StreamInputEvent::MouseMoveAbs { u_norm, v_norm });
        }
    }

    /// Tells the host to drop every key and button this viewer is holding down.
    fn release_all_input(&self) {
        self.held_buttons.store(0, Ordering::Release);
        let _ = self.input_tx.send(StreamInputEvent::ReleaseAll);
    }

    fn sync_swapchain_client_size(&self, new_w: u32, new_h: u32) {
        if new_w < 64 || new_h < 64 {
            return;
        }
        if let Ok(mut guard) = self.swap.lock() {
            if guard.client_w == new_w && guard.client_h == new_h && guard.rtv.is_some() {
                return;
            }
            guard.client_w = new_w;
            guard.client_h = new_h;
            guard.rtv = None;
            // SAFETY: Re-allocates swapchain backbuffer cleanly on resize/DPI scale change.
            unsafe {
                let _ = guard.swap_chain.ResizeBuffers(
                    2,
                    new_w,
                    new_h,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    DXGI_SWAP_CHAIN_FLAG(0),
                );
            }
            guard.rtv = build_rtv(&self.device, &guard.swap_chain);
        }
    }

    fn finish_drag_follow(&self, hwnd: HWND) {
        self.follow_drag.store(false, Ordering::Release);
        // SAFETY: Stops drag-follow timer and focuses the landed viewer window.
        unsafe {
            let _ = KillTimer(Some(hwnd), DRAG_FOLLOW_TIMER_ID);
            let _ = SetForegroundWindow(hwnd);
            let _ = SetFocus(Some(hwnd));
        }
        let _ = self.input_tx.send(StreamInputEvent::FocusRequest);
    }

    fn hide_cursor_locked(&self) {
        // SAFETY: Matches Windows cursor refcounting cleanly without negative runaway.
        unsafe {
            let mut hidden = self.cursor_hidden_count.load(Ordering::Acquire);
            while ShowCursor(false) >= 0 {
                hidden += 1;
                if hidden > 8 {
                    break;
                }
            }
            self.cursor_hidden_count
                .store(hidden + 1, Ordering::Release);
        }
    }

    fn restore_cursor_unlocked(&self) {
        let count = self.cursor_hidden_count.swap(0, Ordering::AcqRel);
        if count > 0 {
            // SAFETY: Balances prior `ShowCursor(false)` calls cleanly.
            unsafe {
                for _ in 0..count {
                    if ShowCursor(true) >= 0 {
                        break;
                    }
                }
            }
        }
    }

    fn set_game_lock(&self, hwnd: HWND, enable: bool) {
        let was_locked = self.game_locked.swap(enable, Ordering::AcqRel);
        if was_locked == enable {
            return;
        }
        if enable {
            let mut rc = RECT::default();
            // SAFETY: Computes client screen-space bounds for cursor confinement.
            unsafe {
                if GetClientRect(hwnd, &raw mut rc).is_ok() {
                    let mut tl = POINT {
                        x: rc.left,
                        y: rc.top,
                    };
                    let mut br = POINT {
                        x: rc.right,
                        y: rc.bottom,
                    };
                    let _ = ClientToScreen(hwnd, &raw mut tl);
                    let _ = ClientToScreen(hwnd, &raw mut br);
                    let screen_rc = RECT {
                        left: tl.x,
                        top: tl.y,
                        right: br.x,
                        bottom: br.y,
                    };
                    let _ = ClipCursor(Some(&raw const screen_rc));
                }
            }
            self.hide_cursor_locked();
            let rid = [RAWINPUTDEVICE {
                usUsagePage: 0x01,
                usUsage: 0x02,
                dwFlags: Default::default(),
                hwndTarget: hwnd,
            }];
            // SAFETY: Captures high-resolution relative mouse deltas only while locked.
            unsafe {
                let _ = RegisterRawInputDevices(&rid, std::mem::size_of::<RAWINPUTDEVICE>() as u32);
            }
            let _ = self.input_tx.send(StreamInputEvent::FocusRequest);
        } else {
            let rid = [RAWINPUTDEVICE {
                usUsagePage: 0x01,
                usUsage: 0x02,
                dwFlags: RIDEV_REMOVE,
                hwndTarget: HWND::default(),
            }];
            // SAFETY: Releases Raw Input mouse registration and OS cursor clip cleanly.
            unsafe {
                let _ = RegisterRawInputDevices(&rid, std::mem::size_of::<RAWINPUTDEVICE>() as u32);
                let _ = ClipCursor(None);
            }
            self.restore_cursor_unlocked();
        }
    }

    fn toggle_fullscreen(&self, hwnd: HWND) {
        let entering = !self.fullscreen.fetch_xor(true, Ordering::AcqRel);
        // SAFETY: Standard Win32 borderless fullscreen toggle preserving WINDOWPLACEMENT.
        unsafe {
            let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
            if entering {
                let mut wp = WINDOWPLACEMENT {
                    length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                    ..Default::default()
                };
                if GetWindowPlacement(hwnd, &raw mut wp).is_ok()
                    && let Ok(mut g) = self.saved_placement.lock()
                {
                    *g = Some(wp);
                }
                let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                let mut mi = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if GetMonitorInfoW(mon, &raw mut mi).as_bool() {
                    SetWindowLongPtrW(
                        hwnd,
                        GWL_STYLE,
                        style & !(WS_OVERLAPPEDWINDOW.0 as isize) | (WS_POPUP.0 as isize),
                    );
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOP),
                        mi.rcMonitor.left,
                        mi.rcMonitor.top,
                        mi.rcMonitor.right - mi.rcMonitor.left,
                        mi.rcMonitor.bottom - mi.rcMonitor.top,
                        SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
                    );
                }
            } else {
                SetWindowLongPtrW(
                    hwnd,
                    GWL_STYLE,
                    style & !(WS_POPUP.0 as isize) | (WS_OVERLAPPEDWINDOW.0 as isize),
                );
                if let Ok(mut g) = self.saved_placement.lock()
                    && let Some(wp) = g.take()
                {
                    let _ = SetWindowPlacement(hwnd, &raw const wp);
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOZORDER
                            | SWP_NOACTIVATE
                            | SWP_NOOWNERZORDER
                            | SWP_FRAMECHANGED
                            | SWP_NOMOVE
                            | SWP_NOSIZE,
                    );
                } else {
                    let wp = WINDOWPLACEMENT {
                        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                        showCmd: SW_SHOWNORMAL.0 as u32,
                        rcNormalPosition: RECT {
                            left: 100,
                            top: 80,
                            right: 1380,
                            bottom: 840,
                        },
                        ..Default::default()
                    };
                    let _ = SetWindowPlacement(hwnd, &raw const wp);
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOP),
                        100,
                        80,
                        1280,
                        760,
                        SWP_NOOWNERZORDER | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
                    );
                }
            }
        }
    }
}

fn build_rtv(device: &ID3D11Device, swap: &IDXGISwapChain1) -> Option<ID3D11RenderTargetView> {
    // SAFETY: Creates render target view for backbuffer 0 cleanly.
    unsafe {
        let backbuf: ID3D11Texture2D = swap.GetBuffer(0).ok()?;
        let mut rtv = None;
        device
            .CreateRenderTargetView(&backbuf, None, Some(&mut rtv))
            .ok()?;
        rtv
    }
}

fn ctrl_and_alt_down() -> bool {
    // SAFETY: Queries asynchronous key state bits safely on message thread.
    unsafe { GetKeyState(i32::from(VK_CONTROL.0)) < 0 && GetKeyState(i32::from(VK_MENU.0)) < 0 }
}

/// Returns `true` when a key combination should stay on the local Windows desktop instead of
/// forwarding into the streamed remote window/display viewer.
fn should_pass_key_to_local_os(vk: u16, alt_down: bool, game_locked: bool) -> bool {
    if game_locked {
        return false;
    }
    if vk == VK_LWIN.0 || vk == VK_RWIN.0 {
        return true;
    }
    alt_down && (vk == VK_F4.0 || vk == VK_SPACE.0 || vk == VK_TAB.0 || vk == VK_ESCAPE.0)
}

/// Window messages report generic Shift/Ctrl/Alt; the host tracks and releases left and right
/// separately, so resolve the side from the scan code.
fn sided_virtual_key(vk: u16, scan_code: u32) -> u16 {
    let extended = scan_code & 0xE000 != 0;
    if vk == VK_SHIFT.0 {
        if scan_code & 0xFF == 0x36 {
            VK_RSHIFT.0
        } else {
            VK_LSHIFT.0
        }
    } else if vk == VK_CONTROL.0 {
        if extended {
            VK_RCONTROL.0
        } else {
            VK_LCONTROL.0
        }
    } else if vk == VK_MENU.0 {
        if extended { VK_RMENU.0 } else { VK_LMENU.0 }
    } else {
        vk
    }
}

/// Whether the cursor is over the video, or being dragged out of it with a button held.
fn cursor_over_client(hwnd: HWND) -> bool {
    let (mut pt, mut rc) = (POINT::default(), RECT::default());
    // SAFETY: Read-only queries into locals.
    unsafe {
        if GetCapture() == hwnd {
            return true;
        }
        if GetCursorPos(&raw mut pt).is_err() || WindowFromPoint(pt) != hwnd {
            return false;
        }
        ScreenToClient(hwnd, &raw mut pt).as_bool()
            && GetClientRect(hwnd, &raw mut rc).is_ok()
            && pt.x >= 0
            && pt.y >= 0
            && pt.x < rc.right
            && pt.y < rc.bottom
    }
}

/// Largest client area for a new app window: most of the monitor the cursor is on.
fn largest_client_size() -> (u32, u32) {
    let mut pt = POINT::default();
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: Cursor and monitor queries into locals.
    let ok = unsafe {
        let _ = GetCursorPos(&raw mut pt);
        GetMonitorInfoW(MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST), &raw mut mi).as_bool()
    };
    if !ok {
        return (1280, 760);
    }
    let w = (mi.rcWork.right - mi.rcWork.left) * 9 / 10;
    let h = (mi.rcWork.bottom - mi.rcWork.top) * 9 / 10;
    (w.max(640) as u32, h.max(480) as u32)
}

fn signed_lo_word(lparam: LPARAM) -> i32 {
    (lparam.0 & 0xFFFF) as i16 as i32
}

fn signed_hi_word(lparam: LPARAM) -> i32 {
    ((lparam.0 >> 16) & 0xFFFF) as i16 as i32
}

fn signed_hi_word_u(wparam: WPARAM) -> i32 {
    ((wparam.0 >> 16) & 0xFFFF) as i16 as i32
}

unsafe extern "system" fn viewer_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: User-data pointer is stored during `CreateWindowExW` lifetime before `WM_DESTROY`.
    let ptr = unsafe { GetWinLong(hwnd, windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA) }
        as *const ViewerShared;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let shared = unsafe { &*ptr };

    match msg {
        WM_SIZE => {
            let new_w = (lparam.0 & 0xFFFF) as u32;
            let new_h = ((lparam.0 >> 16) & 0xFFFF) as u32;
            shared.sync_swapchain_client_size(new_w, new_h);
            if !shared.is_display && wparam.0 != SIZE_MINIMIZED as usize {
                // SAFETY: Restarts the timer, so the host only hears about the final size.
                unsafe { SetTimer(Some(hwnd), RESIZE_TIMER_ID, 200, None) };
            }
            LRESULT(0)
        }
        WM_APP_ICONS => {
            let next = shared.pending_icons.lock().ok().and_then(|mut p| p.take());
            if let Some((taskbar, title)) = next
                && let Ok(mut icons) = shared.icons.lock()
            {
                let mut made = Vec::new();
                for (slot, icon) in [(ICON_BIG, &taskbar), (ICON_SMALL, &title)] {
                    let Some(handle) = image_from_pixels(icon.side, icon.side, None, &icon.bgra)
                    else {
                        continue;
                    };
                    // SAFETY: Runs on the window's thread; `icons` keeps the handle alive.
                    unsafe {
                        SendMessageW(
                            hwnd,
                            WM_SETICON,
                            Some(WPARAM(slot as usize)),
                            Some(LPARAM(handle.0 as isize)),
                        );
                    }
                    made.push(OwnedIcon(handle));
                }
                if made.len() == 2 {
                    *icons = made;
                    if let Err(err) = separate_taskbar_button(hwnd) {
                        tracing::debug!(%err, "viewer keeps the shared taskbar button");
                    }
                } else {
                    icons.extend(made);
                }
            }
            LRESULT(0)
        }
        WM_APP_CURSOR => {
            let next = shared.pending_cursor.lock().ok().and_then(|mut p| p.take());
            if let Some(next) = next
                && let Ok(mut current) = shared.cursor.lock()
            {
                let next = ViewerCursor::new(&next);
                if !shared.is_display && cursor_over_client(hwnd) {
                    // SAFETY: Runs on the viewer's thread while the cursor is over its video.
                    unsafe {
                        let _ = SetCursor(Some(next.handle));
                    }
                }
                *current = next;
            }
            LRESULT(0)
        }
        WM_APP_UPDATE_TITLE => {
            if let Ok(guard) = shared.pending_title.lock() {
                let wide = to_wide_null(&guard);
                // SAFETY: Valid null-terminated UTF-16 buffer for our viewer HWND.
                unsafe {
                    let _ = SetWindowTextW(hwnd, PCWSTR(wide.as_ptr()));
                }
            }
            LRESULT(0)
        }
        WM_APP_FINISH_DRAG_FOLLOW => {
            shared.finish_drag_follow(hwnd);
            LRESULT(0)
        }
        WM_APP_EXIT_FULLSCREEN => {
            if shared.fullscreen.load(Ordering::Acquire) {
                shared.toggle_fullscreen(hwnd);
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == RESIZE_TIMER_ID {
                let mut rc = RECT::default();
                // SAFETY: One-shot timer on our own window.
                let ok = unsafe {
                    let _ = KillTimer(Some(hwnd), RESIZE_TIMER_ID);
                    GetClientRect(hwnd, &raw mut rc).is_ok()
                };
                if ok && rc.right >= 64 && rc.bottom >= 64 {
                    let _ = shared.input_tx.send(StreamInputEvent::Resize {
                        width: rc.right as u32,
                        height: rc.bottom as u32,
                    });
                }
            } else if wparam.0 == DRAG_FOLLOW_TIMER_ID {
                if !shared.follow_drag.load(Ordering::Acquire) {
                    // SAFETY: Stops timer once drag-follow is complete.
                    unsafe {
                        let _ = KillTimer(Some(hwnd), DRAG_FOLLOW_TIMER_ID);
                    }
                } else {
                    let mut pt = POINT::default();
                    let mut wr = RECT::default();
                    // SAFETY: Smoothly keeps dragged viewer titlebar centered under live cursor until mouse-up.
                    unsafe {
                        if GetCursorPos(&raw mut pt).is_ok()
                            && GetWindowRect(hwnd, &raw mut wr).is_ok()
                        {
                            let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
                            let mut mi = MONITORINFO {
                                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                                ..Default::default()
                            };
                            let work_top = if GetMonitorInfoW(mon, &raw mut mi).as_bool() {
                                mi.rcWork.top
                            } else {
                                0
                            };
                            let win_w = (wr.right - wr.left).max(120);
                            let nx = pt.x - win_w / 2;
                            let ny = (pt.y - 18).max(work_top);
                            let _ = SetWindowPos(
                                hwnd,
                                None,
                                nx,
                                ny,
                                0,
                                0,
                                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                            );
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_SETFOCUS => {
            let _ = shared.input_tx.send(StreamInputEvent::FocusRequest);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if !shared.game_locked.load(Ordering::Acquire)
                && !shared.follow_drag.load(Ordering::Acquire)
            {
                let now_ms = shared.opened_at.elapsed().as_millis() as u64;
                let prev_ms = shared.last_move_sent_ms.load(Ordering::Acquire);
                if now_ms.saturating_sub(prev_ms) >= MOVE_THROTTLE_MS {
                    let px = signed_lo_word(lparam);
                    let py = signed_hi_word(lparam);
                    shared.emit_mouse_abs_immediate(px, py);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
        | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP => {
            if msg == WM_LBUTTONDOWN && shared.follow_drag.load(Ordering::Acquire) {
                shared.finish_drag_follow(hwnd);
                return LRESULT(0);
            }
            let (button, pressed) = match msg {
                WM_LBUTTONDOWN => (1, true),
                WM_LBUTTONUP => (1, false),
                WM_RBUTTONDOWN => (2, true),
                WM_RBUTTONUP => (2, false),
                WM_MBUTTONDOWN => (3, true),
                WM_MBUTTONUP => (3, false),
                WM_XBUTTONDOWN => (
                    if ((wparam.0 >> 16) & 0xFFFF) as u16 == XBUTTON1 {
                        4
                    } else {
                        5
                    },
                    true,
                ),
                _ => (
                    if ((wparam.0 >> 16) & 0xFFFF) as u16 == XBUTTON1 {
                        4
                    } else {
                        5
                    },
                    false,
                ),
            };
            let locked = shared.game_locked.load(Ordering::Acquire);
            let bit = 1u32 << (button - 1);
            // The position is sent before the button mask drops so a release outside clamps too.
            if !locked {
                if pressed {
                    shared.held_buttons.fetch_or(bit, Ordering::AcqRel);
                }
                shared.emit_mouse_abs_immediate(signed_lo_word(lparam), signed_hi_word(lparam));
            }
            if !pressed {
                shared.held_buttons.fetch_and(!bit, Ordering::AcqRel);
            }
            if pressed {
                // SAFETY: Ensures viewer foreground focus & mouse capture during drag/hold inside streamed window.
                unsafe {
                    let _ = SetForegroundWindow(hwnd);
                    let _ = SetFocus(Some(hwnd));
                    if !locked {
                        let _ = SetCapture(hwnd);
                    }
                }
                let _ = shared.input_tx.send(StreamInputEvent::FocusRequest);
            } else if !locked && shared.held_buttons.load(Ordering::Acquire) == 0 {
                // SAFETY: Balances `SetCapture` cleanly when not in FPS Game Mouse Lock.
                unsafe {
                    let _ = ReleaseCapture();
                }
            }
            let _ = shared
                .input_tx
                .send(StreamInputEvent::MouseButton { button, pressed });
            LRESULT(0)
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            if !shared.game_locked.load(Ordering::Acquire) {
                let mut pt = POINT {
                    x: signed_lo_word(lparam),
                    y: signed_hi_word(lparam),
                };
                // SAFETY: `WM_MOUSEWHEEL` delivers screen coords; convert to client space cleanly.
                if unsafe { ScreenToClient(hwnd, &raw mut pt) }.as_bool() {
                    shared.emit_mouse_abs_immediate(pt.x, pt.y);
                }
            }
            let delta = signed_hi_word_u(wparam);
            let ev = if msg == WM_MOUSEWHEEL {
                StreamInputEvent::MouseWheel {
                    delta_x: 0,
                    delta_y: delta,
                }
            } else {
                StreamInputEvent::MouseWheel {
                    delta_x: delta,
                    delta_y: 0,
                }
            };
            let _ = shared.input_tx.send(ev);
            LRESULT(0)
        }
        WM_INPUT => {
            if shared.game_locked.load(Ordering::Acquire) {
                let mut size = 0u32;
                let hraw = HRAWINPUT(lparam.0 as *mut c_void);
                let hdr_sz = std::mem::size_of::<RAWINPUTHEADER>() as u32;
                // SAFETY: Queries size then reads relative `RAWINPUT` mouse payload cleanly.
                unsafe {
                    if GetRawInputData(hraw, RID_INPUT, None, &raw mut size, hdr_sz) == 0
                        && size > 0
                        && size <= 256
                    {
                        let mut buf = [0u8; 256];
                        if GetRawInputData(
                            hraw,
                            RID_INPUT,
                            Some(buf.as_mut_ptr().cast()),
                            &raw mut size,
                            hdr_sz,
                        ) == size
                        {
                            let raw = &*(buf.as_ptr().cast::<RAWINPUT>());
                            if raw.header.dwType == RIM_TYPEMOUSE.0 {
                                let mouse = &raw.data.mouse;
                                if (mouse.lLastX != 0 || mouse.lLastY != 0)
                                    && (mouse.usFlags.0 & 1) == 0
                                {
                                    let _ = shared.input_tx.send(StreamInputEvent::MouseDelta {
                                        dx: mouse.lLastX,
                                        dy: mouse.lLastY,
                                    });
                                }
                            }
                        }
                    }
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
            let pressed = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
            let vk = (wparam.0 & 0xFFFF) as u16;
            let mut scan_code = ((lparam.0 >> 16) & 0xFF) as u32;
            if (lparam.0 & (1 << 24)) != 0 {
                scan_code |= 0xE000;
            }
            let is_repeat = pressed && ((lparam.0 >> 30) & 1) == 1;

            if pressed && vk == VK_ESCAPE.0 && shared.follow_drag.load(Ordering::Acquire) {
                shared.finish_drag_follow(hwnd);
                return LRESULT(0);
            }

            // Local viewer hotkeys (`Ctrl+Alt+G` = Game Mouse Lock, `F11` / `Alt+Enter` = Fullscreen,
            // `Ctrl+Alt+D` = Close Extended Display viewer).
            if pressed && !is_repeat && ctrl_and_alt_down() {
                if vk == VK_G_KEY {
                    let next = !shared.game_locked.load(Ordering::Acquire);
                    shared.set_game_lock(hwnd, next);
                    return LRESULT(0);
                }
                if vk == VK_D_KEY
                    && (shared.is_display || shared.fullscreen.load(Ordering::Acquire))
                {
                    // SAFETY: Closes Extended Display viewer cleanly via hotkey.
                    unsafe {
                        let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                    }
                    return LRESULT(0);
                }
            }
            if pressed
                && !is_repeat
                && (vk == VK_F11.0 || (vk == VK_RETURN.0 && (lparam.0 & (1 << 29)) != 0))
            {
                shared.toggle_fullscreen(hwnd);
                return LRESULT(0);
            }

            let alt_down =
                (lparam.0 & (1 << 29)) != 0 || matches!(msg, WM_SYSKEYDOWN | WM_SYSKEYUP);
            if should_pass_key_to_local_os(vk, alt_down, shared.game_locked.load(Ordering::Acquire))
            {
                // SAFETY: Keep local Windows shortcuts (`Alt+F4`, `Alt+Space`, `Alt+Tab`, `Win`) local.
                return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
            }

            let _ = shared.input_tx.send(StreamInputEvent::KeyEvent {
                scan_code,
                virtual_key: u32::from(sided_virtual_key(vk, scan_code)),
                pressed,
            });
            LRESULT(0)
        }
        // The stream already carries the host cursor; hide the local one to avoid a double cursor.
        WM_SETCURSOR if shared.is_display && (lparam.0 & 0xFFFF) as u32 == HTCLIENT => {
            // SAFETY: Clears the cursor only while it is over this viewer's client area.
            unsafe {
                let _ = SetCursor(None);
            }
            LRESULT(1)
        }
        WM_SETCURSOR if (lparam.0 & 0xFFFF) as u32 == HTCLIENT => {
            if let Ok(current) = shared.cursor.lock() {
                // SAFETY: The handle lives as long as `current`.
                unsafe {
                    let _ = SetCursor(Some(current.handle));
                }
            }
            LRESULT(1)
        }
        WM_KILLFOCUS => {
            shared.set_game_lock(hwnd, false);
            shared.release_all_input();
            // SAFETY: Releases mouse capture cleanly when another local window takes focus.
            unsafe {
                let _ = ReleaseCapture();
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => LRESULT(0),
        WM_ACTIVATE => {
            if (wparam.0 & 0xFFFF) == 0 {
                shared.set_game_lock(hwnd, false);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CLOSE => {
            shared.set_game_lock(hwnd, false);
            shared.release_all_input();
            shared.closed.store(true, Ordering::Release);
            // SAFETY: Closes viewer cleanly.
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            clear_taskbar_button(hwnd);
            shared.set_game_lock(hwnd, false);
            shared.closed.store(true, Ordering::Release);
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Lightweight thread-safe control handle to drop drag-follow mode from the daemon runtime.
#[derive(Clone)]
pub struct ViewerControlHandle {
    hwnd_raw: Arc<AtomicIsize>,
    follow_drag: Arc<AtomicBool>,
    pending_cursor: Arc<Mutex<Option<StreamCursor>>>,
    pending_icons: PendingIcons,
}

impl ViewerControlHandle {
    pub fn set_icons(&self, taskbar: ViewerIcon, title: ViewerIcon) {
        if let Ok(mut pending) = self.pending_icons.lock() {
            *pending = Some((taskbar, title));
        }
        let raw = self.hwnd_raw.load(Ordering::Acquire);
        if raw != 0 {
            // SAFETY: Non-blocking; the viewer's thread applies the icons.
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(raw as *mut c_void)),
                    WM_APP_ICONS,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }

    pub fn set_cursor(&self, cursor: StreamCursor) {
        if let Ok(mut pending) = self.pending_cursor.lock() {
            *pending = Some(cursor);
        }
        let raw = self.hwnd_raw.load(Ordering::Acquire);
        if raw != 0 {
            // SAFETY: Non-blocking; the viewer's thread applies the cursor.
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(raw as *mut c_void)),
                    WM_APP_CURSOR,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }

    /// Window handle of the viewer, or 0 before it opens.
    pub fn window(&self) -> u64 {
        self.hwnd_raw.load(Ordering::Acquire) as u64
    }

    pub fn finish_drag_follow(&self) {
        self.follow_drag.store(false, Ordering::Release);
        let raw = self.hwnd_raw.load(Ordering::Acquire);
        if raw != 0 {
            // SAFETY: Notifies viewer message loop to stop drag-follow timer and focus cleanly.
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(raw as *mut c_void)),
                    WM_APP_FINISH_DRAG_FOLLOW,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }

    pub fn exit_fullscreen(&self) {
        let raw = self.hwnd_raw.load(Ordering::Acquire);
        if raw != 0 {
            // SAFETY: Asks the viewer window thread to leave F11 borderless fullscreen cleanly.
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(raw as *mut c_void)),
                    WM_APP_EXIT_FULLSCREEN,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }
}

/// Hardware-accelerated native DXGI window rendering decoded remote frames and capturing viewer input.
pub struct DxgiStreamViewer {
    hwnd_raw: Arc<AtomicIsize>,
    thread_id: Arc<AtomicU32>,
    shared: Arc<ViewerShared>,
    d3d_manager: SendD3dManager,
    converter: Mutex<D3D11VideoColorConverter>,
    input_rx: Mutex<Option<flume::Receiver<StreamInputEvent>>>,
    worker: Option<JoinHandle<()>>,
}

// SAFETY: `D3D11VideoColorConverter` wraps multithread-protected D3D11 interfaces behind `Mutex`.
unsafe impl Send for DxgiStreamViewer {}
// SAFETY: Synchronized via internal Mutexes and atomic flags.
unsafe impl Sync for DxgiStreamViewer {}

impl DxgiStreamViewer {
    /// Creates and shows the native Win32 DXGI viewer window on a dedicated message-loop thread.
    pub fn open(
        title: String,
        video_w: u32,
        video_h: u32,
        spawn_mode: StreamSpawnMode,
        is_display: bool,
    ) -> Result<Self, String> {
        let (input_tx, input_rx) = flume::unbounded();
        let closed = Arc::new(AtomicBool::new(false));
        let game_locked = Arc::new(AtomicBool::new(false));
        let follow_drag = Arc::new(AtomicBool::new(matches!(
            spawn_mode,
            StreamSpawnMode::DragAtCursor { .. }
        )));
        let hwnd_raw = Arc::new(AtomicIsize::new(0));
        let thread_id = Arc::new(AtomicU32::new(0));
        let (init_tx, init_rx) =
            mpsc::sync_channel::<Result<(Arc<ViewerShared>, SendD3dManager), String>>(1);

        let hwnd_ref = Arc::clone(&hwnd_raw);
        let tid_ref = Arc::clone(&thread_id);
        let closed_ref = Arc::clone(&closed);
        let lock_ref = Arc::clone(&game_locked);
        let follow_ref = Arc::clone(&follow_drag);

        let worker = std::thread::Builder::new()
            .name("yestkvm-stream-viewer".into())
            .spawn(move || {
                ensure_winrt_mta();
                // SAFETY: Queries current Win32 thread ID for message posting.
                let tid = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
                tid_ref.store(tid, Ordering::Release);

                match Self::init_on_thread(
                    &title,
                    video_w,
                    video_h,
                    spawn_mode,
                    is_display,
                    input_tx,
                    closed_ref.clone(),
                    lock_ref,
                    follow_ref,
                ) {
                    Ok((hwnd, shared, d3d_manager, raw_arc)) => {
                        hwnd_ref.store(hwnd.0 as isize, Ordering::Release);
                        let _ = init_tx.send(Ok((shared, SendD3dManager(d3d_manager))));
                        let mut msg = windows::Win32::UI::WindowsAndMessaging::MSG::default();
                        // SAFETY: Blocking `GetMessageW` pump for viewer HWND.
                        unsafe {
                            while GetMessageW(&raw mut msg, None, 0, 0).0 > 0 {
                                let _ = TranslateMessage(&raw const msg);
                                DispatchMessageW(&raw const msg);
                            }
                            let _ = SetWindowLongPtrW(
                                hwnd,
                                windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
                                0,
                            );
                        }
                        drop(raw_arc);
                    }
                    Err(err) => {
                        let _ = init_tx.send(Err(err));
                    }
                }
                closed_ref.store(true, Ordering::Release);
            })
            .map_err(|e| format!("spawn stream viewer thread: {e}"))?;

        let (shared, d3d_manager) = init_rx
            .recv()
            .map_err(|_| "stream viewer thread exited during init".to_string())??;
        let converter = Mutex::new(D3D11VideoColorConverter::new(
            shared.device.clone(),
            shared.context.clone(),
        ));

        Ok(Self {
            hwnd_raw,
            thread_id,
            shared,
            d3d_manager,
            converter,
            input_rx: Mutex::new(Some(input_rx)),
            worker: Some(worker),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn init_on_thread(
        title: &str,
        video_w: u32,
        video_h: u32,
        spawn_mode: StreamSpawnMode,
        is_display: bool,
        input_tx: flume::Sender<StreamInputEvent>,
        closed: Arc<AtomicBool>,
        game_locked: Arc<AtomicBool>,
        follow_drag: Arc<AtomicBool>,
    ) -> Result<
        (
            HWND,
            Arc<ViewerShared>,
            IMFDXGIDeviceManager,
            Arc<ViewerShared>,
        ),
        String,
    > {
        let (device, context) = create_d3d11_device()?;
        let d3d_manager = create_dxgi_device_manager(&device)?;
        // SAFETY: Current module handle + dark charcoal brush for viewer class.
        let hinstance: HINSTANCE = unsafe { GetModuleHandleW(None) }
            .map_err(|e| format!("GetModuleHandleW: {e}"))?
            .into();
        let class_name = w!("YestKvmStreamViewerClass");
        // Register once per process; the class owns its background brush.
        static REGISTER_CLASS: std::sync::Once = std::sync::Once::new();
        REGISTER_CLASS.call_once(|| {
            // SAFETY: Creates the brush and registers the viewer class a single time.
            unsafe {
                let bg_brush: HBRUSH = CreateSolidBrush(COLORREF(0x0016_1410));
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(viewer_wnd_proc),
                    hInstance: hinstance,
                    lpszClassName: class_name,
                    hbrBackground: bg_brush,
                    ..Default::default()
                };
                let _ = RegisterClassW(&raw const wc);
            }
        });

        let (max_cw, max_ch) = largest_client_size();
        let (init_cw, init_ch, win_x, win_y, win_w, win_h, style, init_fullscreen) =
            match spawn_mode {
                StreamSpawnMode::BorderlessFullscreen => {
                    let mut pt = POINT::default();
                    // SAFETY: Resolves cursor monitor work area (above taskbar) for maximized extended display.
                    unsafe {
                        let _ = GetCursorPos(&raw mut pt);
                    }
                    let mon = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };
                    let mut mi = MONITORINFO {
                        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                        ..Default::default()
                    };
                    let (mx, my, mw, mh) = if unsafe { GetMonitorInfoW(mon, &raw mut mi) }.as_bool()
                    {
                        (
                            mi.rcWork.left,
                            mi.rcWork.top,
                            (mi.rcWork.right - mi.rcWork.left).max(640),
                            (mi.rcWork.bottom - mi.rcWork.top).max(480),
                        )
                    } else {
                        // SAFETY: Primary display size fallback.
                        unsafe {
                            (
                                0,
                                0,
                                GetSystemMetrics(SM_CXSCREEN).max(640),
                                GetSystemMetrics(SM_CYSCREEN).max(480),
                            )
                        }
                    };
                    (
                        mw as u32,
                        mh as u32,
                        mx,
                        my,
                        mw,
                        mh,
                        WS_OVERLAPPEDWINDOW | WS_VISIBLE | WS_MAXIMIZE,
                        false,
                    )
                }
                StreamSpawnMode::DragAtCursor { cursor_x, cursor_y } => {
                    let (cw, ch) = align_and_clamp_dimensions(video_w, video_h, max_cw, max_ch);
                    let mut rect = RECT {
                        left: 0,
                        top: 0,
                        right: cw as i32,
                        bottom: ch as i32,
                    };
                    // SAFETY: Computes outer window dimensions from desired client size.
                    unsafe {
                        let _ = AdjustWindowRectEx(
                            &raw mut rect,
                            WS_OVERLAPPEDWINDOW,
                            false,
                            WINDOW_EX_STYLE(0),
                        );
                    }
                    let ww = (rect.right - rect.left).max(480);
                    let wh = (rect.bottom - rect.top).max(320);
                    let mut pt = POINT {
                        x: cursor_x,
                        y: cursor_y,
                    };
                    // SAFETY: Prefers live cursor position on target PC for instant titlebar attachment.
                    unsafe {
                        let _ = GetCursorPos(&raw mut pt);
                    }
                    let mon = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };
                    let mut mi = MONITORINFO {
                        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                        ..Default::default()
                    };
                    let work_top = if unsafe { GetMonitorInfoW(mon, &raw mut mi) }.as_bool() {
                        mi.rcWork.top
                    } else {
                        0
                    };
                    (
                        cw,
                        ch,
                        pt.x - ww / 2,
                        (pt.y - 18).max(work_top),
                        ww,
                        wh,
                        WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                        false,
                    )
                }
                StreamSpawnMode::NormalWindow => {
                    let (cw, ch) = align_and_clamp_dimensions(video_w, video_h, max_cw, max_ch);
                    let mut rect = RECT {
                        left: 0,
                        top: 0,
                        right: cw as i32,
                        bottom: ch as i32,
                    };
                    // SAFETY: Computes outer window dimensions from desired client size.
                    unsafe {
                        let _ = AdjustWindowRectEx(
                            &raw mut rect,
                            WS_OVERLAPPEDWINDOW,
                            false,
                            WINDOW_EX_STYLE(0),
                        );
                    }
                    let ww = (rect.right - rect.left).max(320);
                    let wh = (rect.bottom - rect.top).max(240);
                    (
                        cw,
                        ch,
                        100,
                        80,
                        ww,
                        wh,
                        WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                        false,
                    )
                }
            };

        let wide_title = to_wide_null(title);

        // SAFETY: Creates visible hardware viewer window on this thread.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class_name,
                PCWSTR(wide_title.as_ptr()),
                style,
                win_x,
                win_y,
                win_w,
                win_h,
                None,
                None,
                Some(hinstance),
                None,
            )
        }
        .map_err(|e| format!("CreateWindowExW stream viewer: {e}"))?;

        let dxgi_dev: IDXGIDevice = device
            .cast()
            .map_err(|e| format!("viewer cast IDXGIDevice: {e}"))?;
        // SAFETY: Retrieves DXGI factory2 for swap chain creation.
        let swap_chain: IDXGISwapChain1 = unsafe {
            let adapter = dxgi_dev
                .GetAdapter()
                .map_err(|e| format!("GetAdapter: {e}"))?;
            let factory: IDXGIFactory2 = adapter
                .GetParent()
                .map_err(|e| format!("GetParent(IDXGIFactory2): {e}"))?;
            let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: init_cw.max(64),
                Height: init_ch.max(64),
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: false.into(),
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: 0,
            };
            factory
                .CreateSwapChainForHwnd(&device, hwnd, &raw const desc, None, None)
                .map_err(|e| format!("CreateSwapChainForHwnd: {e}"))?
        };

        let rtv = build_rtv(&device, &swap_chain);
        let shared = Arc::new(ViewerShared {
            cursor: Mutex::new(ViewerCursor::new(&StreamCursor::System(ARROW_CURSOR))),
            pending_cursor: Arc::default(),
            icons: Mutex::default(),
            pending_icons: Arc::default(),
            input_tx,
            closed,
            game_locked,
            follow_drag,
            is_display,
            fullscreen: AtomicBool::new(init_fullscreen),
            cursor_hidden_count: std::sync::atomic::AtomicI32::new(0),
            opened_at: Instant::now(),
            last_move_sent_ms: AtomicU64::new(0),
            held_buttons: AtomicU32::new(0),
            saved_placement: Mutex::new(None),
            pending_title: Mutex::new(title.to_string()),
            device,
            context,
            swap: Mutex::new(SwapChainState {
                client_w: init_cw.max(64),
                client_h: init_ch.max(64),
                video_w: video_w.max(64),
                video_h: video_h.max(64),
                swap_chain,
                rtv,
            }),
            exact: Mutex::default(),
        });

        let raw_arc = Arc::clone(&shared);
        let ptr = Arc::as_ptr(&raw_arc) as isize;
        // SAFETY: `raw_arc` stays alive until `GetMessageW` exits on this thread; sync initial HiDPI client rect.
        unsafe {
            SetWindowLongPtrW(
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
                ptr,
            );
            let mut actual_rc = RECT::default();
            if GetClientRect(hwnd, &raw mut actual_rc).is_ok() {
                let actual_w = (actual_rc.right - actual_rc.left).max(64) as u32;
                let actual_h = (actual_rc.bottom - actual_rc.top).max(64) as u32;
                shared.sync_swapchain_client_size(actual_w, actual_h);
            }
            if !is_display {
                let _ = SetTimer(Some(hwnd), RESIZE_TIMER_ID, 200, None);
            }
            if matches!(spawn_mode, StreamSpawnMode::DragAtCursor { .. }) {
                let _ = SetForegroundWindow(hwnd);
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOP),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
                );
                let _ = SetTimer(Some(hwnd), DRAG_FOLLOW_TIMER_ID, 12, None);
            } else if matches!(spawn_mode, StreamSpawnMode::BorderlessFullscreen) {
                let _ = SetForegroundWindow(hwnd);
            }
        }

        Ok((hwnd, shared, d3d_manager, raw_arc))
    }

    pub fn control_handle(&self) -> ViewerControlHandle {
        ViewerControlHandle {
            hwnd_raw: Arc::clone(&self.hwnd_raw),
            follow_drag: Arc::clone(&self.shared.follow_drag),
            pending_cursor: Arc::clone(&self.shared.pending_cursor),
            pending_icons: Arc::clone(&self.shared.pending_icons),
        }
    }

    pub fn d3d_manager(&self) -> &SendD3dManager {
        &self.d3d_manager
    }

    pub fn closed_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shared.closed)
    }

    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::Acquire)
    }

    pub fn is_game_locked(&self) -> bool {
        self.shared.game_locked.load(Ordering::Acquire)
    }

    pub fn is_fullscreen(&self) -> bool {
        self.shared.fullscreen.load(Ordering::Acquire)
    }

    pub fn take_input_receiver(&self) -> Option<flume::Receiver<StreamInputEvent>> {
        self.input_rx.lock().ok().and_then(|mut g| g.take())
    }

    pub fn set_title(&self, title: String) {
        if let Ok(mut g) = self.shared.pending_title.lock() {
            *g = title;
        }
        let raw = self.hwnd_raw.load(Ordering::Acquire);
        if raw != 0 {
            // SAFETY: Posts non-blocking notification to message thread to update caption.
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(raw as *mut c_void)),
                    WM_APP_UPDATE_TITLE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }

    /// Blits a decoded NV12 frame onto the DXGI SwapChain backbuffer and presents immediately.
    /// A video frame of `width` x `height` changed these tiles, so they show video again.
    pub fn video_changed_tiles(&self, width: u32, height: u32, changed: &[TileStamp]) {
        if let Ok(mut layer) = self.shared.exact.lock() {
            layer.canvas_for(width, height).on_video(changed);
        }
    }

    pub fn exact_tiles(&self) -> ExactTiles {
        ExactTiles {
            shared: Arc::clone(&self.shared),
        }
    }

    pub fn present_frame(&self, frame: &DecodedVideoFrame) -> Result<(), String> {
        if self.is_closed() {
            return Err("viewer window closed".into());
        }
        let (crop_w, crop_h) = match frame {
            DecodedVideoFrame::GpuTexture { crop, .. } => {
                (crop.2.max(1) as u32, crop.3.max(1) as u32)
            }
            DecodedVideoFrame::CpuNv12 { crop, .. } => (crop.2.max(1) as u32, crop.3.max(1) as u32),
        };
        let mut guard = self
            .shared
            .swap
            .lock()
            .map_err(|_| "viewer swap mutex poisoned".to_string())?;
        guard.video_w = crop_w;
        guard.video_h = crop_h;
        let cw = guard.client_w.max(64);
        let ch = guard.client_h.max(64);
        let viewport = compute_letterbox_viewport(cw as i32, ch as i32, crop_w, crop_h);

        if let Some(ref rtv) = guard.rtv {
            // SAFETY: Clears letterbox surround before blitting decoded video frame.
            unsafe {
                self.shared
                    .context
                    .ClearRenderTargetView(rtv, &COLOR_LETTERBOX_DARK);
            }
        }

        // SAFETY: Accesses swapchain backbuffer 0 cleanly.
        let backbuf: ID3D11Texture2D = unsafe { guard.swap_chain.GetBuffer(0) }
            .map_err(|e| format!("SwapChain::GetBuffer(0): {e}"))?;
        if let Ok(mut conv) = self.converter.lock() {
            conv.present_nv12_to_bgra(frame, &backbuf, cw, ch, viewport)?;
        }
        if let Ok(mut layer) = self.shared.exact.lock() {
            layer.draw_over_video(
                &self.shared.device,
                &self.shared.context,
                &backbuf,
                viewport,
                (crop_w, crop_h),
            );
        }
        // SAFETY: Immediate 0-interval present for minimal frame latency.
        let hr = unsafe { guard.swap_chain.Present(0, DXGI_PRESENT(0)) };
        hr.ok().map_err(|e| format!("SwapChain::Present: {e}"))?;
        Ok(())
    }

    pub fn close(&mut self) {
        self.shared.closed.store(true, Ordering::Release);
        let raw = self.hwnd_raw.load(Ordering::Acquire);
        if raw != 0 {
            // SAFETY: Requests window thread teardown cleanly.
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(raw as *mut c_void)),
                    WM_CLOSE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
        let tid = self.thread_id.load(Ordering::Acquire);
        if let Some(handle) = self.worker.take() {
            let _ = tid;
            let _ = handle.join();
        }
    }
}

impl Drop for DxgiStreamViewer {
    fn drop(&mut self) {
        self.close();
    }
}

/// Self-contained animated test window (`WM_PAINT`) used by `yestkvm stream self-test` when
/// no external target HWND is specified.
pub fn spawn_self_test_source_window() -> Result<(u64, JoinHandle<()>), String> {
    let hwnd_raw = Arc::new(AtomicIsize::new(0));
    let hwnd_ref = Arc::clone(&hwnd_raw);
    let (tx, rx) = mpsc::sync_channel::<Result<u64, String>>(1);
    static SELF_TEST_TICK: AtomicU32 = AtomicU32::new(0);

    unsafe extern "system" fn test_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            // An app that hangs, for tests.
            m if m == windows::Win32::UI::WindowsAndMessaging::WM_APP + 77 => {
                std::thread::sleep(std::time::Duration::from_millis(wparam.0 as u64));
                LRESULT(0)
            }
            WM_TIMER => {
                SELF_TEST_TICK.fetch_add(1, Ordering::Relaxed);
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                LRESULT(0)
            }
            windows::Win32::UI::WindowsAndMessaging::WM_PAINT => {
                use windows::Win32::Graphics::Gdi::{
                    BeginPaint, EndPaint, FillRect, PAINTSTRUCT, SetBkMode, SetTextColor,
                    TRANSPARENT, TextOutW,
                };
                let mut ps = PAINTSTRUCT::default();
                let tick = SELF_TEST_TICK.load(Ordering::Relaxed) as i32;
                unsafe {
                    let dc = BeginPaint(hwnd, &raw mut ps);
                    let mut client = RECT::default();
                    let _ = GetClientRect(hwnd, &raw mut client);
                    let bg = CreateSolidBrush(COLORREF(0x0080_7C16)); // #167C80 teal BGR
                    let _ = FillRect(dc, &raw const client, bg);
                    let _ = windows::Win32::Graphics::Gdi::DeleteObject(bg.into());

                    // Animated sweeping gold bar so WGC emits continuous 60fps DWM frames.
                    let w = (client.right - client.left).max(120);
                    let bar_w = 80;
                    let x = (tick * 8) % (w - bar_w + 1).max(1);
                    let bar = RECT {
                        left: x,
                        top: 90,
                        right: x + bar_w,
                        bottom: 150,
                    };
                    let gold = CreateSolidBrush(COLORREF(0x005A_A0C9)); // #C9A05A gold BGR
                    let _ = FillRect(dc, &raw const bar, gold);
                    let _ = windows::Win32::Graphics::Gdi::DeleteObject(gold.into());

                    // Still text below the bar, where the stream sends exact pixels.
                    SetBkMode(dc, TRANSPARENT);
                    SetTextColor(dc, COLORREF(0x00FF_FFFF));
                    for (i, line) in [
                        "The quick brown fox jumps over the lazy dog 0123456789",
                        "Sharp text should keep its own colors on the other PC",
                        "il1| O0 rn m ,.;: {} [] () <> /\\ @#$%^&*",
                    ]
                    .iter()
                    .enumerate()
                    {
                        let wide: Vec<u16> = line.encode_utf16().collect();
                        let _ = TextOutW(dc, 12, 230 + i as i32 * 22, &wide);
                    }
                    let _ = EndPaint(hwnd, &raw const ps);
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                unsafe {
                    let _ = KillTimer(Some(hwnd), 1);
                    let _ = DestroyWindow(hwnd);
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                unsafe {
                    let _ = KillTimer(Some(hwnd), 1);
                    PostQuitMessage(0);
                }
                LRESULT(0)
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    let handle = std::thread::Builder::new()
        .name("yestkvm-stream-selftest-src".into())
        .spawn(move || {
            let Ok(hmod) = (unsafe { GetModuleHandleW(None) }) else {
                let _ = tx.send(Err("GetModuleHandleW failed".into()));
                return;
            };
            let hinst: HINSTANCE = hmod.into();
            let class_name = w!("YestKvmSelfTestSourceClass");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(test_wnd_proc),
                hInstance: hinst,
                lpszClassName: class_name,
                ..Default::default()
            };
            unsafe {
                let _ = RegisterClassW(&raw const wc);
            }
            let title = w!("Yest KVM Stream Self-Test Source");
            let Ok(hwnd) = (unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    class_name,
                    title,
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    40,
                    40,
                    640,
                    380,
                    None,
                    None,
                    Some(hinst),
                    None,
                )
            }) else {
                let _ = tx.send(Err("CreateWindowExW self-test source failed".into()));
                return;
            };
            unsafe {
                let _ = SetTimer(Some(hwnd), 1, 16, None);
            }
            hwnd_ref.store(hwnd.0 as isize, Ordering::Release);
            let _ = tx.send(Ok(hwnd.0 as u64));

            let mut msg = windows::Win32::UI::WindowsAndMessaging::MSG::default();
            unsafe {
                while GetMessageW(&raw mut msg, None, 0, 0).0 > 0 {
                    let _ = TranslateMessage(&raw const msg);
                    DispatchMessageW(&raw const msg);
                }
            }
        })
        .map_err(|e| format!("spawn self-test source window: {e}"))?;

    let id = rx
        .recv()
        .map_err(|_| "self-test source window thread failed".to_string())??;
    Ok((id, handle))
}

/// Closes a test source HWND spawned via [`spawn_self_test_source_window`].
pub fn close_hwnd(hwnd_id: u64) {
    if hwnd_id != 0 {
        // SAFETY: Signals window thread cleanly to destroy HWND.
        unsafe {
            let _ = PostMessageW(
                Some(HWND(hwnd_id as *mut c_void)),
                WM_CLOSE,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::should_pass_key_to_local_os;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        VK_ESCAPE, VK_F4, VK_LWIN, VK_RETURN, VK_RWIN, VK_SPACE, VK_TAB,
    };

    #[test]
    fn generic_modifiers_resolve_to_their_side() {
        use super::sided_virtual_key;
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            VK_CONTROL, VK_LCONTROL, VK_LSHIFT, VK_MENU, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_SHIFT,
        };
        assert_eq!(sided_virtual_key(VK_SHIFT.0, 0x2A), VK_LSHIFT.0);
        assert_eq!(sided_virtual_key(VK_SHIFT.0, 0x36), VK_RSHIFT.0);
        assert_eq!(sided_virtual_key(VK_CONTROL.0, 0x1D), VK_LCONTROL.0);
        assert_eq!(sided_virtual_key(VK_CONTROL.0, 0xE01D), VK_RCONTROL.0);
        assert_eq!(sided_virtual_key(VK_MENU.0, 0xE038), VK_RMENU.0);
        assert_eq!(sided_virtual_key(u16::from(b'A'), 0x1E), u16::from(b'A'));
    }

    #[test]
    fn local_os_shortcuts_bypass_viewer_unless_game_locked() {
        assert!(should_pass_key_to_local_os(VK_LWIN.0, false, false));
        assert!(should_pass_key_to_local_os(VK_RWIN.0, false, false));
        assert!(should_pass_key_to_local_os(VK_F4.0, true, false));
        assert!(should_pass_key_to_local_os(VK_SPACE.0, true, false));
        assert!(should_pass_key_to_local_os(VK_TAB.0, true, false));
        assert!(should_pass_key_to_local_os(VK_ESCAPE.0, true, false));

        assert!(!should_pass_key_to_local_os(VK_F4.0, false, false));
        assert!(!should_pass_key_to_local_os(VK_TAB.0, false, false));
        assert!(!should_pass_key_to_local_os(b'A' as u16, false, false));
        assert!(!should_pass_key_to_local_os(VK_RETURN.0, false, false));
        assert!(!should_pass_key_to_local_os(VK_RETURN.0, true, false));

        // Game Lock keeps all shortcuts inside the game.
        assert!(!should_pass_key_to_local_os(VK_LWIN.0, false, true));
        assert!(!should_pass_key_to_local_os(VK_TAB.0, true, true));
        assert!(!should_pass_key_to_local_os(VK_F4.0, true, true));
    }
}

#[cfg(test)]
mod cursor_tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::GetIconInfo;

    #[test]
    fn app_cursor_is_rebuilt_with_its_hotspot() {
        let pixels = [10, 20, 30, 255].repeat(24 * 24);
        let cursor = cursor_from_pixels(24, 24, (6, 9), &pixels).unwrap();
        let mut info = ICONINFO::default();
        // SAFETY: Reads and then frees the cursor made above.
        unsafe {
            GetIconInfo(HICON(cursor.0), &raw mut info).unwrap();
            let _ = DeleteObject(info.hbmColor.into());
            let _ = DeleteObject(info.hbmMask.into());
            let _ = DestroyCursor(cursor);
        }
        assert!(!info.fIcon.as_bool());
        assert_eq!((info.xHotspot, info.yHotspot), (6, 9));
    }

    #[test]
    fn bad_cursors_from_the_peer_fall_back_to_the_arrow() {
        assert!(cursor_from_pixels(24, 24, (0, 0), &[0; 16]).is_none());
        assert!(cursor_from_pixels(0, 24, (0, 0), &[]).is_none());
        assert!(cursor_from_pixels(200, 1, (0, 0), &[0; 800]).is_none());
        let arrow = ViewerCursor::new(&StreamCursor::System(ARROW_CURSOR)).handle;
        assert!(!arrow.is_invalid());
        assert_eq!(ViewerCursor::new(&StreamCursor::System(7)).handle, arrow);
    }
}
