//! Win32 non-activating, per-monitor DPI-aware overlay placement, DWM styling,
//! parent console attachment for CLI flags under `windows_subsystem = "windows"`,
//! clipboard copy helper, and QPC latency tracking.

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::os::windows::io::AsRawHandle;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::Foundation::{
    CloseHandle, GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DWM_BB_ENABLE, DWM_BLURBEHIND, DWMWA_CAPTION_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmEnableBlurBehindWindow, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, DeleteObject, GetMonitorInfoW, HGDIOBJ, HRGN, InvalidateRect,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
    SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Shell::{
    DefSubclassProc, ITaskbarList, NIF_INFO, NIIF_RESPECT_QUIET_TIME, NIIF_USER, NIM_MODIFY,
    NIN_BALLOONUSERCLICK, NOTIFYICONDATAW, SetWindowSubclass, Shell_NotifyIconW, TaskbarList,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, GWL_EXSTYLE, GetCursorPos, GetForegroundWindow, GetWindowLongPtrW, HICON,
    HWND_TOPMOST, ICON_BIG, ICON_SMALL, ICONINFO, IsWindowVisible, RegisterWindowMessageW, SW_HIDE,
    SW_RESTORE, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SWP_SHOWWINDOW, SendMessageW, SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    WM_SETICON, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
};
use windows::core::{BOOL, w};

const CF_UNICODETEXT_FMT: u32 = 13;

/// Attaches stdout/stderr to the launching terminal when invoked via PowerShell/CMD under
/// `windows_subsystem = "windows"` so `--version` and `--check` print cleanly.
pub fn attach_parent_console_if_present() {
    // SAFETY: Best-effort attach to parent console; fails harmlessly when launched from Explorer or piped.
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

/// What `tray-icon` asks Windows to send for everything that happens to its icon. It passes on
/// clicks on the icon, but not on a notification.
const TRAY_MESSAGE: u32 = 6002;
static NOTICE_CLICKED: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn see_notice_click(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    if message == TRAY_MESSAGE && lparam.0 as u32 == NIN_BALLOONUSERCLICK {
        NOTICE_CLICKED.store(true, Ordering::Release);
    }
    // SAFETY: Hands the message on unchanged.
    unsafe { DefSubclassProc(window, message, wparam, lparam) }
}

/// Lets [`take_notice_click`] see clicks on the notifications of the icon that `window` belongs to.
pub fn watch_notice_clicks(window: isize) {
    // SAFETY: The window was made on this thread and the function lives as long as the program.
    unsafe {
        let _ = SetWindowSubclass(HWND(window as *mut _), Some(see_notice_click), 1, 0);
    }
}

pub fn take_notice_click() -> bool {
    NOTICE_CLICKED.swap(false, Ordering::AcqRel)
}

fn copy_text<const N: usize>(text: &str) -> [u16; N] {
    let mut copied = [0; N];
    for (to, from) in copied[..N - 1].iter_mut().zip(text.encode_utf16()) {
        *to = from;
    }
    copied
}

/// Shows a Windows notification from the icon that `window` belongs to.
pub fn show_tray_notice(window: isize, title: &str, text: &str) {
    let mut notice = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: HWND(window as *mut _),
        uFlags: NIF_INFO,
        szInfoTitle: copy_text(title),
        szInfo: copy_text(text),
        dwInfoFlags: NIIF_USER | NIIF_RESPECT_QUIET_TIME,
        ..Default::default()
    };
    if !change_tray_icon(&mut notice) {
        tracing::info!("Windows did not take the notification");
    }
}

/// Whether the icon of `change.hWnd` is there and Windows changed it.
fn change_tray_icon(change: &mut NOTIFYICONDATAW) -> bool {
    // `tray-icon` counts its icons from 1, together with their names, and doesn't tell the number.
    (1..=4).any(|id| {
        change.uID = id;
        // SAFETY: Windows only reads the filled-in struct.
        unsafe { Shell_NotifyIconW(NIM_MODIFY, change) }.as_bool()
    })
}

/// Adds the icon that `window` belongs to again if it is missing. Right after sign-in the taskbar
/// can be too busy to take it. Returns whether it was missing.
pub fn bring_back_tray_icon(window: isize) -> bool {
    let hwnd = HWND(window as *mut _);
    let mut nothing = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        ..Default::default()
    };
    let missing = !change_tray_icon(&mut nothing);
    if missing {
        // `tray-icon` adds its icon when Windows says that there is a new taskbar.
        // SAFETY: A message without pointers to a window of this thread.
        unsafe {
            let new_taskbar = RegisterWindowMessageW(w!("TaskbarCreated"));
            SendMessageW(hwnd, new_taskbar, None, None);
        }
    }
    missing
}

/// Enables per-monitor DPI v2 awareness prior to window creation.
pub fn enable_per_monitor_dpi_awareness() {
    // SAFETY: Standard Win32 DPI awareness opt-in called once at process startup.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// Extracts the Win32 `HWND` from a realized Slint window.
pub fn extract_hwnd(window: &slint::Window) -> Option<HWND> {
    let wh = window.window_handle();
    let handle = wh.window_handle().ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(win32) => Some(HWND(win32.hwnd.get() as *mut core::ffi::c_void)),
        _ => None,
    }
}

/// Requests light title bar chrome (`DWMWA_USE_IMMERSIVE_DARK_MODE = FALSE`) on Windows 10/11.
pub fn apply_light_titlebar(hwnd: HWND) {
    let dark = BOOL(0);
    // SAFETY: Writes 4-byte BOOL into `DwmSetWindowAttribute` for our own window.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark).cast(),
            std::mem::size_of_val(&dark) as u32,
        );
    }
}

/// Applies clean Windows 11 light title bar chrome (`#FFFFFF`) matching the Yest KVM header.
pub fn apply_windows_light_titlebar(hwnd: HWND) {
    apply_light_titlebar(hwnd);
    let caption_bgr: u32 = 0x00FF_FFFF;
    // SAFETY: Writes 4-byte COLORREF into `DWMWA_CAPTION_COLOR`; harmlessly ignored on Windows 10.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_CAPTION_COLOR,
            (&raw const caption_bgr).cast(),
            std::mem::size_of_val(&caption_bgr) as u32,
        );
    }
}

/// Requests dark title bar chrome (`DWMWA_USE_IMMERSIVE_DARK_MODE`) on Windows 10/11.
#[allow(dead_code)]
pub fn apply_dark_titlebar(hwnd: HWND) {
    let dark = BOOL(1);
    // SAFETY: Writes 4-byte BOOL into `DwmSetWindowAttribute` for our own window.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark).cast(),
            std::mem::size_of_val(&dark) as u32,
        );
    }
}

/// Applies the dark abyssal teal titlebar (`#112226`) when dark chrome is explicitly requested.
#[allow(dead_code)]
pub fn apply_brand_titlebar(hwnd: HWND) {
    apply_dark_titlebar(hwnd);
    let caption_bgr: u32 = 0x0026_2211;
    // SAFETY: Writes 4-byte COLORREF into `DWMWA_CAPTION_COLOR`; harmlessly ignored on Windows 10.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_CAPTION_COLOR,
            (&raw const caption_bgr).cast(),
            std::mem::size_of_val(&caption_bgr) as u32,
        );
    }
}

/// Disables winit's default `with_transparent(true)` DWM blur-behind glass effect so the
/// software-rendered overlay surface is always composited opaquely.
pub fn disable_dwm_transparency(hwnd: HWND) {
    let bb = DWM_BLURBEHIND {
        dwFlags: DWM_BB_ENABLE,
        fEnable: BOOL(0),
        hRgnBlur: HRGN::default(),
        fTransitionOnMaximized: BOOL(0),
    };
    // SAFETY: Disables DWM glass blur-behind on our own overlay HWND.
    unsafe {
        let _ = DwmEnableBlurBehindWindow(hwnd, &raw const bb);
    }
}

/// Converts logical Slint sizes (96-DPI base) into physical monitor pixels clamped to work area.
pub fn scale_logical_to_physical(
    width_logical: i32,
    height_logical: i32,
    dpi_x: u32,
    dpi_y: u32,
    work_width: i32,
    work_height: i32,
) -> (i32, i32) {
    let sx = f64::from(dpi_x.max(96)) / 96.0;
    let sy = f64::from(dpi_y.max(96)) / 96.0;
    let phys_w = (f64::from(width_logical.max(1)) * sx).round() as i32;
    let phys_h = (f64::from(height_logical.max(1)) * sy).round() as i32;
    let max_w = (work_width - 32).max(320);
    let max_h = (work_height - 32).max(200);
    (phys_w.min(max_w), phys_h.min(max_h))
}

/// Explicitly removes `hwnd` from the Windows taskbar switcher via `ITaskbarList::DeleteTab`.
pub fn remove_from_taskbar(hwnd: HWND) {
    // SAFETY: Best-effort STA COM init (S_OK, S_FALSE, or RPC_E_CHANGED_MODE) + ITaskbarList::DeleteTab.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        if let Ok(tb) =
            CoCreateInstance::<_, ITaskbarList>(&TaskbarList, None, CLSCTX_INPROC_SERVER)
            && tb.HrInit().is_ok()
        {
            let _ = tb.DeleteTab(hwnd);
        }
    }
}

/// Applies `WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST` (hiding first so Explorer drops
/// any taskbar tab button immediately, then removing via `ITaskbarList`) and Win11 rounded corners.
pub fn configure_non_activating_overlay(hwnd: HWND) {
    // SAFETY: Hides window before updating `GWL_EXSTYLE` so Explorer removes its taskbar button cleanly.
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
        let current = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let updated = (current & !(WS_EX_APPWINDOW.0 as isize))
            | (WS_EX_NOACTIVATE.0 as isize)
            | (WS_EX_TOOLWINDOW.0 as isize)
            | (WS_EX_TOPMOST.0 as isize);
        let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, updated);
        let corner = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const corner).cast(),
            std::mem::size_of_val(&corner) as u32,
        );
        disable_dwm_transparency(hwnd);
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
    }
    remove_from_taskbar(hwnd);
}

fn create_hicon_from_rgba(rgba: &[u8], width: u32, height: u32) -> Option<HICON> {
    let expected = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(4);
    if width == 0 || height == 0 || rgba.len() != expected {
        return None;
    }
    let mut bgra = Vec::with_capacity(rgba.len());
    for &[r, g, b, a] in rgba.as_chunks::<4>().0 {
        bgra.extend_from_slice(&[b, g, r, a]);
    }

    // SAFETY: Creates temporary GDI color/mask bitmaps, builds an HICON, and frees the bitmaps.
    unsafe {
        let color_bmp = CreateBitmap(
            width as i32,
            height as i32,
            1,
            32,
            Some(bgra.as_ptr().cast()),
        );
        if color_bmp.is_invalid() {
            return None;
        }
        let mask_stride = (width as usize).div_ceil(16) * 2;
        let mask_bits = vec![0u8; mask_stride * (height as usize)];
        let mask_bmp = CreateBitmap(
            width as i32,
            height as i32,
            1,
            1,
            Some(mask_bits.as_ptr().cast()),
        );
        if mask_bmp.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(color_bmp.0));
            return None;
        }
        let icon_info = ICONINFO {
            fIcon: BOOL(1),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let icon_res = CreateIconIndirect(&raw const icon_info);
        let _ = DeleteObject(HGDIOBJ(color_bmp.0));
        let _ = DeleteObject(HGDIOBJ(mask_bmp.0));
        icon_res.ok()
    }
}

/// Assigns an RGBA icon bitmap as both `ICON_BIG` and `ICON_SMALL` for `hwnd`.
#[allow(dead_code)]
pub fn set_window_icon_rgba(hwnd: HWND, rgba: &[u8], width: u32, height: u32) {
    if let Some(hicon) = create_hicon_from_rgba(rgba, width, height) {
        let lparam = windows::Win32::Foundation::LPARAM(hicon.0 as isize);
        // SAFETY: `hicon` remains valid for the window's lifetime.
        unsafe {
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(windows::Win32::Foundation::WPARAM(ICON_BIG as usize)),
                Some(lparam),
            );
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(windows::Win32::Foundation::WPARAM(ICON_SMALL as usize)),
                Some(lparam),
            );
        }
    }
}

/// Assigns separate `ICON_BIG` (taskbar/Alt+Tab squircle) and `ICON_SMALL` (light caption) icons.
pub fn set_window_icon_split_rgba(
    hwnd: HWND,
    big_rgba: &[u8],
    big_w: u32,
    big_h: u32,
    small_rgba: &[u8],
    small_w: u32,
    small_h: u32,
) {
    if let Some(big) = create_hicon_from_rgba(big_rgba, big_w, big_h) {
        // SAFETY: Sends owned HICON handle to `WM_SETICON(ICON_BIG)`.
        unsafe {
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(windows::Win32::Foundation::WPARAM(ICON_BIG as usize)),
                Some(windows::Win32::Foundation::LPARAM(big.0 as isize)),
            );
        }
    }
    if let Some(small) = create_hicon_from_rgba(small_rgba, small_w, small_h) {
        // SAFETY: Sends owned HICON handle to `WM_SETICON(ICON_SMALL)`.
        unsafe {
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(windows::Win32::Foundation::WPARAM(ICON_SMALL as usize)),
                Some(windows::Win32::Foundation::LPARAM(small.0 as isize)),
            );
        }
    }
    // SAFETY: Forces DWM frame redraw so the updated titlebar icon appears immediately.
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
    }
}

/// Computes centered physical `(x, y, width, height)` for the overlay on the cursor's monitor.
pub fn compute_overlay_rect_on_active_monitor(
    width_logical: i32,
    height_logical: i32,
) -> (i32, i32, i32, i32) {
    let mut pt = POINT::default();
    // SAFETY: Reads active cursor coordinate to pick the target monitor.
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    // SAFETY: Resolves monitor nearest `pt`.
    let hmon = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };
    let mut mon_info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };

    let (dpi_x, dpi_y) = {
        let mut dx = 0u32;
        let mut dy = 0u32;
        // SAFETY: Queries effective monitor DPI under Per-Monitor Aware V2.
        if unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &raw mut dx, &raw mut dy) }.is_ok()
            && dx >= 96
        {
            (dx, dy)
        } else {
            (96, 96)
        }
    };

    if unsafe { GetMonitorInfoW(hmon, &mut mon_info) }.as_bool() {
        let work = mon_info.rcWork;
        let work_w = work.right - work.left;
        let work_h = work.bottom - work.top;
        let (pw, ph) =
            scale_logical_to_physical(width_logical, height_logical, dpi_x, dpi_y, work_w, work_h);
        let cx = work.left + ((work_w - pw) / 2);
        let cy = work.top + ((work_h - ph) / 2);
        (cx, cy, pw, ph)
    } else {
        let (pw, ph) =
            scale_logical_to_physical(width_logical, height_logical, dpi_x, dpi_y, 1920, 1080);
        (200, 160, pw, ph)
    }
}

/// Displays the pre-warmed overlay centered and DPI-scaled on the cursor's active monitor and returns QPC ms.
pub fn show_overlay_on_active_monitor(hwnd: HWND, width_logical: i32, height_logical: i32) -> f64 {
    let mut freq = 0i64;
    let mut start = 0i64;
    // SAFETY: Queries monotonic high-resolution performance counter.
    unsafe {
        let _ = QueryPerformanceFrequency(&mut freq);
        let _ = QueryPerformanceCounter(&mut start);
    }

    let (x, y, phys_w, phys_h) =
        compute_overlay_rect_on_active_monitor(width_logical, height_logical);

    // SAFETY: Shows pre-warmed window topmost without stealing activation (`SWP_NOACTIVATE`),
    // ensures non-activating / tool-window styles did not drift, and invalidates for full repaint.
    unsafe {
        let current = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let required = (WS_EX_NOACTIVATE.0 as isize)
            | (WS_EX_TOOLWINDOW.0 as isize)
            | (WS_EX_TOPMOST.0 as isize);
        if (current & required) != required || (current & (WS_EX_APPWINDOW.0 as isize)) != 0 {
            let _ = ShowWindow(hwnd, SW_HIDE);
            let updated = (current & !(WS_EX_APPWINDOW.0 as isize)) | required;
            let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, updated);
            let corner = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                (&raw const corner).cast(),
                std::mem::size_of_val(&corner) as u32,
            );
            remove_from_taskbar(hwnd);
        }
        disable_dwm_transparency(hwnd);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            x,
            y,
            phys_w,
            phys_h,
            SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_FRAMECHANGED,
        );
        let _ = InvalidateRect(Some(hwnd), None, false);
    }

    let mut end = 0i64;
    // SAFETY: Reads QPC stop timestamp.
    unsafe {
        let _ = QueryPerformanceCounter(&mut end);
    }
    if freq > 0 {
        ((end - start) as f64 / freq as f64) * 1000.0
    } else {
        0.0
    }
}

/// Checks that an already-realized hidden overlay `HWND` stays hidden and retains
/// `WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST` without `WS_EX_APPWINDOW`,
/// re-applying configuration & `ITaskbarList::DeleteTab` if styles or visibility drifted.
pub fn ensure_overlay_excluded_from_taskbar(hwnd: HWND) {
    // SAFETY: Queries Win32 `IsWindowVisible` and `GWL_EXSTYLE` of our own overlay window.
    let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
    let current = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
    let required =
        (WS_EX_NOACTIVATE.0 as isize) | (WS_EX_TOOLWINDOW.0 as isize) | (WS_EX_TOPMOST.0 as isize);
    if visible || (current & required) != required || (current & (WS_EX_APPWINDOW.0 as isize)) != 0
    {
        configure_non_activating_overlay(hwnd);
    }
}

/// Hides the overlay window without destroying it and ensures it stays excluded from the taskbar.
pub fn hide_overlay(hwnd: HWND) {
    // SAFETY: Hides our own overlay window cleanly.
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
    ensure_overlay_excluded_from_taskbar(hwnd);
}

/// Returns the current Win32 foreground window if valid.
pub fn current_foreground_window() -> Option<HWND> {
    // SAFETY: Queries current desktop foreground HWND.
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_invalid() { None } else { Some(hwnd) }
}

/// Restores focus to a previously active foreground HWND (best-effort).
pub fn restore_foreground_window(hwnd: HWND) {
    // SAFETY: Restores foreground focus after one-time hidden overlay pre-warm.
    unsafe {
        let _ = SetForegroundWindow(hwnd);
    }
}

/// Restores and brings an existing `yestkvm-ui` window to the foreground cleanly.
pub fn bring_window_to_front(hwnd: HWND) {
    // SAFETY: Raises our own Settings/Control Center window on tray activation.
    unsafe {
        let _ = ShowWindow(hwnd, SW_RESTORE);
        let _ = SetForegroundWindow(hwnd);
    }
}

/// Copies UTF-16 text into the Windows clipboard cleanly (unlocking before `SetClipboardData`).
pub fn copy_text_to_clipboard(owner: Option<HWND>, text: &str) -> Result<(), String> {
    let mut opened = false;
    for attempt in 0..5 {
        // SAFETY: Short-lived clipboard lock owned by `owner` HWND for user-triggered Copy button.
        if unsafe { OpenClipboard(owner) }.is_ok() {
            opened = true;
            break;
        }
        if attempt < 4 {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
    if !opened {
        return Err("Unable to open clipboard".into());
    }

    struct CloseGuard;
    impl Drop for CloseGuard {
        fn drop(&mut self) {
            // SAFETY: Paired with successful `OpenClipboard`.
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }
    let _guard = CloseGuard;

    // SAFETY: Clears clipboard before writing UTF-16 block.
    unsafe { EmptyClipboard() }.map_err(|e| format!("EmptyClipboard failed: {e}"))?;

    let mut utf16: Vec<u16> = text.encode_utf16().collect();
    utf16.push(0);
    let byte_len = utf16.len() * 2;
    let mut bytes = Vec::with_capacity(byte_len);
    for unit in utf16 {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }

    // SAFETY: Allocates movable HGLOBAL sized to UTF-16 bytes.
    let hglobal: HGLOBAL = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) }
        .map_err(|e| format!("GlobalAlloc failed: {e}"))?;
    let locked = unsafe { GlobalLock(hglobal) };
    if locked.is_null() {
        // SAFETY: Not yet passed to OS, so caller must free on lock error.
        unsafe {
            let _ = GlobalFree(Some(hglobal));
        }
        return Err("GlobalLock failed".into());
    }
    // SAFETY: `locked` has capacity `bytes.len()`; unlock BEFORE `SetClipboardData`.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), locked.cast::<u8>(), bytes.len());
        let _ = GlobalUnlock(hglobal);
    }

    // SAFETY: Windows takes ownership of `hglobal` when `SetClipboardData` succeeds.
    match unsafe { SetClipboardData(CF_UNICODETEXT_FMT, Some(HANDLE(hglobal.0))) } {
        Ok(_) => Ok(()),
        Err(e) => {
            // SAFETY: Only free if `SetClipboardData` failed.
            unsafe {
                let _ = GlobalFree(Some(hglobal));
            }
            Err(format!("SetClipboardData failed: {e}"))
        }
    }
}

/// RAII Win32 Job Object that ensures the isolated `--daemon` child process terminates
/// immediately if the GUI parent exits or crashes.
pub struct ChildJobGuard(HANDLE);

impl Drop for ChildJobGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: Closes owned Job Object handle (`KILL_ON_JOB_CLOSE`).
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Assigns `child` to a new Win32 Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
pub fn create_kill_on_close_job(child: &std::process::Child) -> Option<ChildJobGuard> {
    // SAFETY: Creates an unnamed local job object and sets `KILL_ON_JOB_CLOSE` limit.
    let job = unsafe { CreateJobObjectW(None, None) }.ok()?;
    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let set_ok = unsafe {
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&raw const info).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    }
    .is_ok();
    if !set_ok {
        unsafe {
            let _ = CloseHandle(job);
        }
        return None;
    }

    let child_handle = HANDLE(child.as_raw_handle());
    if unsafe { AssignProcessToJobObject(job, child_handle) }.is_err() {
        unsafe {
            let _ = CloseHandle(job);
        }
        return None;
    }
    Some(ChildJobGuard(job))
}

#[cfg(test)]
mod tests {
    #[test]
    #[ignore = "adds a tray icon; run alone: cargo test -p kvm-ui -- --ignored lost_tray_icon"]
    fn a_lost_tray_icon_comes_back() {
        let tray = crate::tray::TrayHandle::create().unwrap();
        let window = tray.window();
        assert!(!super::bring_back_tray_icon(window), "it is there");
        let lost = (1..=4).filter(|id| {
            let icon = super::NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<super::NOTIFYICONDATAW>() as u32,
                hWnd: super::HWND(window as *mut _),
                uID: *id,
                ..Default::default()
            };
            // SAFETY: Removes the test's own icon.
            unsafe {
                use windows::Win32::UI::Shell::{NIM_DELETE, Shell_NotifyIconW};
                Shell_NotifyIconW(NIM_DELETE, &raw const icon).as_bool()
            }
        });
        assert_eq!(lost.count(), 1);
        assert!(super::bring_back_tray_icon(window), "it was missing");
        assert!(!super::bring_back_tray_icon(window), "it is back");
    }

    use super::scale_logical_to_physical;

    #[test]
    fn scale_logical_to_physical_matches_150pct_and_clamps_small_screens() {
        // ASUS-TUF: 2560x1600 @ 150% DPI (144)
        assert_eq!(
            scale_logical_to_physical(920, 458, 144, 144, 2560, 1552),
            (1380, 687)
        );
        // USER-PC: 1920x1080 @ 100% DPI (96)
        assert_eq!(
            scale_logical_to_physical(920, 458, 96, 96, 1920, 1040),
            (920, 458)
        );
        // Small work area clamps cleanly inside 32 px margin
        assert_eq!(
            scale_logical_to_physical(920, 458, 192, 192, 1280, 720),
            (1248, 688)
        );
    }
}
