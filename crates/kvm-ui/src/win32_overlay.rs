//! Win32 non-activating, per-monitor DPI-aware overlay placement, DWM styling,
//! parent console attachment for CLI flags under `windows_subsystem = "windows"`,
//! clipboard copy helper, and QPC latency tracking.

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::os::windows::io::AsRawHandle;
use windows::Win32::Foundation::{CloseHandle, GlobalFree, HANDLE, HGLOBAL, HWND, POINT};
use windows::Win32::Graphics::Dwm::{
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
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
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_EXSTYLE, GetCursorPos, GetWindowLongPtrW, HWND_TOPMOST, SW_HIDE, SW_RESTORE,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
    SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, ShowWindow, WS_EX_APPWINDOW,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
};
use windows::core::BOOL;

const CF_UNICODETEXT_FMT: u32 = 13;

/// Attaches stdout/stderr to the launching terminal when invoked via PowerShell/CMD under
/// `windows_subsystem = "windows"` so `--version` and `--check` print cleanly.
pub fn attach_parent_console_if_present() {
    // SAFETY: Best-effort attach to parent console; fails harmlessly when launched from Explorer or piped.
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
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

/// Requests dark title bar chrome (`DWMWA_USE_IMMERSIVE_DARK_MODE`) on Windows 10/11.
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

/// Applies `WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST` (while stripping
/// `WS_EX_APPWINDOW`) and Windows 11 rounded corners so the overlay never steals focus
/// or shows in the taskbar / native Windows Alt+Tab list.
pub fn configure_non_activating_overlay(hwnd: HWND) {
    // SAFETY: Updates extended window styles and DWM corner preference on our own overlay `HWND`.
    unsafe {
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

    // SAFETY: Shows pre-warmed window topmost without stealing activation (`SWP_NOACTIVATE`)
    // and ensures non-activating / tool-window styles did not drift across Slint `show()`.
    unsafe {
        let current = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let required = (WS_EX_NOACTIVATE.0 as isize)
            | (WS_EX_TOOLWINDOW.0 as isize)
            | (WS_EX_TOPMOST.0 as isize);
        if (current & required) != required || (current & (WS_EX_APPWINDOW.0 as isize)) != 0 {
            let updated = (current & !(WS_EX_APPWINDOW.0 as isize)) | required;
            let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, updated);
        }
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
