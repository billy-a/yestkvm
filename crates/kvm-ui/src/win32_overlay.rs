//! Win32 non-activating, per-monitor DPI-aware overlay placement & QPC latency tracking.

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_EXSTYLE, GetCursorPos, GetWindowLongPtrW, HWND_TOPMOST, SW_HIDE, SWP_FRAMECHANGED,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetWindowLongPtrW,
    SetWindowPos, ShowWindow, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
};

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

/// Applies `WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST` so showing the overlay
/// never steals OS keyboard focus or registers in the Windows taskbar.
pub fn configure_non_activating_overlay(hwnd: HWND) {
    // SAFETY: Updates extended window styles on our own overlay `HWND`.
    unsafe {
        let current = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let updated = current
            | (WS_EX_NOACTIVATE.0 as isize)
            | (WS_EX_TOOLWINDOW.0 as isize)
            | (WS_EX_TOPMOST.0 as isize);
        let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, updated);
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

/// Displays the pre-warmed overlay centered on the cursor's active monitor and returns QPC ms.
pub fn show_overlay_on_active_monitor(hwnd: HWND, width_px: i32, height_px: i32) -> f64 {
    let mut freq = 0i64;
    let mut start = 0i64;
    // SAFETY: Queries monotonic high-resolution performance counter.
    unsafe {
        let _ = QueryPerformanceFrequency(&mut freq);
        let _ = QueryPerformanceCounter(&mut start);
    }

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

    let (x, y) = if unsafe { GetMonitorInfoW(hmon, &mut mon_info) }.as_bool() {
        let work = mon_info.rcWork;
        let cx = work.left + ((work.right - work.left - width_px) / 2);
        let cy = work.top + ((work.bottom - work.top - height_px) / 2);
        (cx, cy)
    } else {
        (200, 160)
    };

    // SAFETY: Shows pre-warmed window topmost without stealing activation (`SWP_NOACTIVATE`).
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            x,
            y,
            width_px,
            height_px,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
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

/// Hides the pre-warmed overlay window without destroying it.
pub fn hide_overlay(hwnd: HWND) {
    // SAFETY: Hides our own overlay window cleanly.
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}
