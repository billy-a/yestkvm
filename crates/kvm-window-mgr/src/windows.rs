//! Windows window manager backend (`EnumWindows` 4-layer filter, freeze-proof icon
//! extraction, `SetForegroundWindow` escalation, UIPI detection, and `SetWinEventHook` watcher).

use crate::{
    AltTabCandidateFlags, FocusResult, IconBitmap, WindowChangeEvent, WindowManager,
    WindowMgrError, bgra_to_rgba_scaled, compute_thumbnail_fit, passes_alt_tab_filter,
};
use kvm_core::{
    ARROW_CURSOR, DpiScale, MAX_CURSOR_SIZE, MonitorRect, PeerId, SYSTEM_CURSORS, StreamCursor,
    WindowId, WindowInfo,
};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, GetLastError, HANDLE, HWND, LPARAM, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, ClientToScreen, CreateCompatibleBitmap,
    CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject, EnumDisplayMonitors, GetDC,
    GetDIBits, GetMonitorInfoW, GetObjectW, HALFTONE, HBITMAP, HDC, HGDIOBJ, HMONITOR,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MONITORINFOEXW, MonitorFromWindow, ReleaseDC, SRCCOPY,
    SelectObject, SetStretchBltMode, StretchBlt,
};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES;
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::System::Power::{
    ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, EXECUTION_STATE, SetThreadExecutionState,
};
use windows::Win32::System::RemoteDesktop::{
    WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK, WTSFreeMemory, WTSINFOEXW,
    WTSQuerySessionInformationW, WTSSessionInfoEx,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, GetUserObjectInformationW,
    OpenInputDesktop, UOI_NAME,
};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId, OpenProcess,
    OpenProcessToken, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SetFocus, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON, VK_XBUTTON1, VK_XBUTTON2,
};
use windows::Win32::UI::Shell::{SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON, SHGetFileInfoW};
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, BringWindowToTop, CURSORINFO, DestroyIcon,
    DispatchMessageW, EnumWindows, GA_ROOTOWNER, GCLP_HICON, GCLP_HICONSM, GWL_EXSTYLE,
    GetAncestor, GetClassLongPtrW, GetClientRect, GetCursorInfo, GetCursorPos, GetForegroundWindow,
    GetIconInfo, GetLastActivePopup, GetMessageW, GetSystemMetrics, GetWindowLongPtrW,
    GetWindowRect, GetWindowThreadProcessId, HCURSOR, HICON, HWND_TOP, ICON_BIG, ICON_SMALL,
    ICON_SMALL2, ICONINFO, InternalGetWindowText, IsIconic, IsWindow, IsWindowVisible, IsZoomed,
    LoadCursorW, MSG, PM_NOREMOVE, PW_RENDERFULLCONTENT, PeekMessageW, PostThreadMessageW,
    SM_MOUSEPRESENT, SMTO_ABORTIFHUNG, SW_RESTORE, SW_SHOW, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SendMessageTimeoutW, SetForegroundWindow, SetWindowPos,
    ShowWindow, ShowWindowAsync, TranslateMessage, WM_CANCELMODE, WM_GETICON, WM_NULL, WM_QUIT,
    WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, PCWSTR, PWSTR};

const ICON_TIMEOUT_MS: u32 = 50;
/// How long an app may take to answer before it is treated as one that hangs.
const ANSWER_TIMEOUT_MS: u32 = 150;
/// Larger icons are scaled down to this.
const MAX_ICON_SIZE: u32 = 48;

const EVENT_SYSTEM_FOREGROUND: u32 = 0x0003;
const EVENT_SYSTEM_MOVESIZESTART: u32 = 0x000A;
const EVENT_SYSTEM_MOVESIZEEND: u32 = 0x000B;
const EVENT_OBJECT_CREATE: u32 = 0x8000;
const EVENT_OBJECT_DESTROY: u32 = 0x8001;
const EVENT_OBJECT_SHOW: u32 = 0x8002;
const EVENT_OBJECT_HIDE: u32 = 0x8003;
const EVENT_OBJECT_NAMECHANGE: u32 = 0x800C;
const WINEVENT_OUTOFCONTEXT: u32 = 0x0000;
const WINEVENT_SKIPOWNPROCESS: u32 = 0x0002;

struct HandleGuard(HANDLE);
impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: Valid Win32 `HANDLE` owned by this scope.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct GdiObjGuard(HBITMAP);
impl Drop for GdiObjGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: Valid `HBITMAP` returned by `GetIconInfo`.
            unsafe {
                let _ = DeleteObject(self.0.into());
            }
        }
    }
}

struct DcGuard(HDC);
impl Drop for DcGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: Releases screen DC acquired via `GetDC(None)`.
            unsafe {
                let _ = ReleaseDC(None, self.0);
            }
        }
    }
}

struct MemDcGuard(HDC);
impl Drop for MemDcGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: Deletes memory DC created via `CreateCompatibleDC`.
            unsafe {
                let _ = DeleteDC(self.0);
            }
        }
    }
}

struct SelectedObjGuard {
    dc: HDC,
    old: HGDIOBJ,
}
impl Drop for SelectedObjGuard {
    fn drop(&mut self) {
        if !self.old.0.is_null() {
            // SAFETY: Restores previous GDI object before deleting the selected bitmap/DC.
            unsafe {
                let _ = SelectObject(self.dc, self.old);
            }
        }
    }
}

struct OwnedIconGuard(HICON);
impl Drop for OwnedIconGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: Only called on owned `HICON` handles created by `SHGetFileInfoW`.
            unsafe {
                let _ = DestroyIcon(self.0);
            }
        }
    }
}

struct ThreadAttachGuard {
    fg_tid: u32,
    cur_tid: u32,
    attached: bool,
}

impl Drop for ThreadAttachGuard {
    fn drop(&mut self) {
        if self.attached {
            // SAFETY: Detaches previously attached thread input queues.
            unsafe {
                let _ = AttachThreadInput(self.fg_tid, self.cur_tid, false);
            }
        }
    }
}

/// Win32 Alt+Tab window enumerator, freeze-proof icon extractor, and foreground focuser.
pub struct WindowsWindowManager {
    local_peer_id: PeerId,
    local_peer_name: String,
    mru_timestamps: Mutex<HashMap<WindowId, u64>>,
    last_foreground_id: Mutex<Option<WindowId>>,
    mru_seq: AtomicU64,
    current_elevated: bool,
    /// Last cursor handle and what it looks like.
    last_cursor: Mutex<Option<(usize, StreamCursor)>>,
}

impl WindowsWindowManager {
    pub fn new(local_peer_id: PeerId, local_peer_name: impl Into<String>) -> Self {
        Self {
            local_peer_id,
            local_peer_name: local_peer_name.into(),
            mru_timestamps: Mutex::new(HashMap::new()),
            last_foreground_id: Mutex::new(None),
            mru_seq: AtomicU64::new(epoch_millis_now()),
            current_elevated: is_current_process_elevated(),
            last_cursor: Mutex::new(None),
        }
    }

    pub const fn to_hwnd(window_id: WindowId) -> HWND {
        HWND(window_id.0 as usize as *mut core::ffi::c_void)
    }

    pub fn from_hwnd(hwnd: HWND) -> WindowId {
        WindowId(hwnd.0 as usize as u64)
    }

    /// Updates local MRU ordering timestamp when foreground focus changes.
    pub fn note_foreground(&self, window_id: WindowId) {
        let ts = self.next_mru_timestamp();
        if let Ok(mut map) = self.mru_timestamps.lock() {
            map.insert(window_id, ts);
        }
    }

    fn next_mru_timestamp(&self) -> u64 {
        let now = epoch_millis_now();
        let mut prev = self.mru_seq.load(Ordering::Relaxed);
        loop {
            let next = now.max(prev + 1);
            match self.mru_seq.compare_exchange_weak(
                prev,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return next,
                Err(actual) => prev = actual,
            }
        }
    }
}

impl Default for WindowsWindowManager {
    fn default() -> Self {
        let host = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows-PC".into());
        Self::new(PeerId::from_bytes([0u8; 32]), host)
    }
}

impl WindowManager for WindowsWindowManager {
    fn list_windows(&self) -> Result<Vec<WindowInfo>, WindowMgrError> {
        let mut raw_hwnds: Vec<HWND> = Vec::new();
        let ctx_ptr: *mut Vec<HWND> = &raw mut raw_hwnds;
        // SAFETY: `ctx_ptr` remains valid for the synchronous duration of `EnumWindows`.
        let _ = unsafe { EnumWindows(Some(enum_windows_proc), LPARAM(ctx_ptr as isize)) };

        // SAFETY: Reads active foreground window handle.
        let fg_hwnd = unsafe { GetForegroundWindow() };
        let fg_id = (!fg_hwnd.is_invalid()).then(|| Self::from_hwnd(fg_hwnd));
        if let Some(id) = fg_id
            && let Ok(mut prev_fg) = self.last_foreground_id.lock()
            && *prev_fg != Some(id)
        {
            *prev_fg = Some(id);
            self.note_foreground(id);
        }

        let mut results = Vec::new();
        let mut mru_map = self
            .mru_timestamps
            .lock()
            .map_err(|_| WindowMgrError::Backend("MRU map mutex poisoned".into()))?;

        let fallback_base = mru_map.values().copied().max().unwrap_or(1);

        for (order_idx, hwnd) in raw_hwnds.into_iter().enumerate() {
            let Some((title, app_name, is_elevated)) = inspect_alt_tab_candidate(hwnd) else {
                continue;
            };
            let window_id = Self::from_hwnd(hwnd);
            let ts = *mru_map.entry(window_id).or_insert_with(|| {
                fallback_base.saturating_sub((order_idx as u64).saturating_add(1))
            });

            results.push(WindowInfo {
                peer_id: self.local_peer_id,
                peer_name: self.local_peer_name.clone(),
                window_id,
                app_name,
                title,
                icon_hash: None,
                thumbnail_hash: None,
                is_elevated,
                last_active_ms: ts,
            });
        }

        // Prune closed windows from the MRU cache.
        mru_map.retain(|id, _| results.iter().any(|w| w.window_id == *id));

        Ok(results)
    }

    fn extract_icon(&self, window_id: WindowId) -> Result<Option<IconBitmap>, WindowMgrError> {
        let hwnd = Self::to_hwnd(window_id);
        // SAFETY: Checks window handle validity before sending icon timeout query.
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            return Ok(None);
        }

        if let Some(borrowed) = query_borrowed_window_icon(hwnd)
            && let Some(bmp) = extract_hicon_bitmap(borrowed)
        {
            return Ok(Some(bmp));
        }

        if let Some((exe_path, _)) = query_window_process_info(hwnd)
            && let Some(owned) = extract_exe_shell_icon(&exe_path)
        {
            return Ok(extract_hicon_bitmap(owned.0));
        }

        Ok(None)
    }

    fn focus_window(&self, window_id: WindowId) -> Result<FocusResult, WindowMgrError> {
        let hwnd = Self::to_hwnd(window_id);
        // SAFETY: Validates target window exists.
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            return Ok(FocusResult::NotFound);
        }

        let target_elevated = query_window_process_info(hwnd).is_some_and(|(_, elev)| elev);
        if target_elevated && !self.current_elevated {
            return Ok(FocusResult::ElevatedDenied);
        }

        // Ensure background tokio worker threads initialize a Win32 message queue before `AttachThreadInput`.
        let mut dummy_msg = MSG::default();
        // SAFETY: Non-blocking `PM_NOREMOVE` probe initializes thread input state if missing.
        unsafe {
            let _ = PeekMessageW(&mut dummy_msg, None, 0, 0, PM_NOREMOVE);
        }

        // SAFETY: Reads foreground window and thread IDs to attach input queues temporarily.
        let fg_hwnd = unsafe { GetForegroundWindow() };
        let fg_tid = if !fg_hwnd.is_invalid() {
            // SAFETY: Valid foreground `HWND`.
            unsafe { GetWindowThreadProcessId(fg_hwnd, None) }
        } else {
            0
        };
        // SAFETY: Reads target window's thread ID.
        let target_tid = unsafe { GetWindowThreadProcessId(hwnd, None) };
        // SAFETY: Reads current thread ID.
        let cur_tid = unsafe { GetCurrentThreadId() };

        // Sharing input with a thread that hangs would hang this one, which also moves the mouse.
        let target_answers = answers(hwnd);
        let fg_answers = if fg_hwnd == hwnd {
            target_answers
        } else {
            answers(fg_hwnd)
        };
        let attached_fg = if fg_tid != 0 && fg_tid != cur_tid && fg_answers {
            // SAFETY: Temporarily attaches current thread input queue to foreground thread.
            unsafe { AttachThreadInput(cur_tid, fg_tid, true) }.as_bool()
        } else {
            false
        };
        let _fg_attach_guard = ThreadAttachGuard {
            fg_tid: cur_tid,
            cur_tid: fg_tid,
            attached: attached_fg,
        };

        let attached_target =
            if target_answers && target_tid != 0 && target_tid != cur_tid && target_tid != fg_tid {
                // SAFETY: Temporarily attaches current thread input queue to target window thread.
                unsafe { AttachThreadInput(cur_tid, target_tid, true) }.as_bool()
            } else {
                false
            };
        let _target_attach_guard = ThreadAttachGuard {
            fg_tid: cur_tid,
            cur_tid: target_tid,
            attached: attached_target,
        };

        // SAFETY: Restores minimized windows or ensures visible before foreground activation.
        unsafe {
            let show = if IsIconic(hwnd).as_bool() {
                SW_RESTORE
            } else {
                SW_SHOW
            };
            if target_answers {
                let _ = ShowWindow(hwnd, show);
            } else {
                let _ = ShowWindowAsync(hwnd, show);
            }
            let _ = AllowSetForegroundWindow(ASFW_ANY);
        }

        if !target_answers {
            // It is drawn in front once it answers again.
            // SAFETY: Neither call waits for the window.
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOP),
                    0,
                    0,
                    0,
                    0,
                    SWP_ASYNCWINDOWPOS | SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
                let _ = SetForegroundWindow(hwnd);
            }
            self.note_foreground(window_id);
            return Ok(FocusResult::Focused);
        }

        // SAFETY: Escalates z-order, foreground focus, and retries once if another window raced focus.
        let mut brought = unsafe { BringWindowToTop(hwnd) }.is_ok();
        let mut set_fg = unsafe { SetForegroundWindow(hwnd) }.as_bool();
        unsafe {
            let _ = SetFocus(Some(hwnd));
        }
        let mut now_fg = unsafe { GetForegroundWindow() } == hwnd;
        if !now_fg {
            brought = unsafe { BringWindowToTop(hwnd) }.is_ok() || brought;
            set_fg = unsafe { SetForegroundWindow(hwnd) }.as_bool() || set_fg;
            unsafe {
                let _ = SetFocus(Some(hwnd));
            }
            now_fg = unsafe { GetForegroundWindow() } == hwnd;
        }

        if now_fg || set_fg || brought {
            if let Ok(mut prev_fg) = self.last_foreground_id.lock() {
                *prev_fg = Some(window_id);
            }
            self.note_foreground(window_id);
            Ok(FocusResult::Focused)
        } else if target_elevated {
            Ok(FocusResult::ElevatedDenied)
        } else {
            Ok(FocusResult::NotFound)
        }
    }

    fn window_center(&self, window_id: WindowId) -> Result<Option<(i32, i32)>, WindowMgrError> {
        let hwnd = Self::to_hwnd(window_id);
        let mut rect = RECT::default();
        // SAFETY: Checks valid `HWND` and writes screen coordinates into `rect`.
        if unsafe { IsWindow(Some(hwnd)) }.as_bool()
            && unsafe { GetWindowRect(hwnd, &mut rect) }.is_ok()
        {
            let cx = rect.left + (rect.right - rect.left) / 2;
            let cy = rect.top + (rect.bottom - rect.top) / 2;
            return Ok(Some((cx, cy)));
        }
        Ok(None)
    }

    fn list_monitors(&self) -> Result<Vec<MonitorRect>, WindowMgrError> {
        let mut monitors: Vec<MonitorRect> = Vec::new();
        let vec_ptr = &raw mut monitors;
        // SAFETY: `enum_monitors_proc` writes only during synchronous `EnumDisplayMonitors`.
        let ok = unsafe {
            EnumDisplayMonitors(
                None,
                None,
                Some(enum_monitors_proc),
                LPARAM(vec_ptr as isize),
            )
        };
        if !ok.as_bool() && monitors.is_empty() {
            return Err(WindowMgrError::Backend("EnumDisplayMonitors failed".into()));
        }
        Ok(monitors)
    }

    fn capture_thumbnail(
        &self,
        window_id: WindowId,
        max_width: u32,
        max_height: u32,
    ) -> Result<Option<IconBitmap>, WindowMgrError> {
        let hwnd = Self::to_hwnd(window_id);
        // SAFETY: Validates non-minimized top-level window before `PrintWindow`.
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool() || unsafe { IsIconic(hwnd) }.as_bool() {
            return Ok(None);
        }

        // Skip capturing our own process's windows (in-process GUI + daemon shares PID) to avoid
        // synchronous `WM_PRINT` re-entrancy against the Slint event loop.
        let mut owner_pid = 0u32;
        // SAFETY: Reads owning PID of valid `hwnd`.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut owner_pid));
        }
        if owner_pid == std::process::id() {
            return Ok(None);
        }

        let mut rect = RECT::default();
        // SAFETY: Reads screen bounds of `hwnd`.
        if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
            return Ok(None);
        }
        let win_w = rect.right - rect.left;
        let win_h = rect.bottom - rect.top;
        if win_w < 32 || win_h < 32 || win_w > 3840 || win_h > 2160 {
            return Ok(None);
        }

        let Some((dst_w, dst_h)) =
            compute_thumbnail_fit(win_w as u32, win_h as u32, max_width, max_height)
        else {
            return Ok(None);
        };

        // SAFETY: Acquires screen DC, renders full content offscreen, and downscales via `HALFTONE`.
        let screen_dc = unsafe { GetDC(None) };
        if screen_dc.is_invalid() {
            return Ok(None);
        }
        let _screen_guard = DcGuard(screen_dc);

        let src_dc = unsafe { CreateCompatibleDC(Some(screen_dc)) };
        if src_dc.is_invalid() {
            return Ok(None);
        }
        let _src_dc_guard = MemDcGuard(src_dc);

        let src_bmp = unsafe { CreateCompatibleBitmap(screen_dc, win_w, win_h) };
        if src_bmp.is_invalid() {
            return Ok(None);
        }
        let _src_bmp_guard = GdiObjGuard(src_bmp);
        let old_src = unsafe { SelectObject(src_dc, HGDIOBJ(src_bmp.0)) };
        let _src_sel_guard = SelectedObjGuard {
            dc: src_dc,
            old: old_src,
        };

        let mut rendered =
            unsafe { PrintWindow(hwnd, src_dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)) }
                .as_bool();
        if !rendered {
            rendered = unsafe { PrintWindow(hwnd, src_dc, PRINT_WINDOW_FLAGS(0)) }.as_bool();
        }
        if !rendered {
            return Ok(None);
        }

        let dst_dc = unsafe { CreateCompatibleDC(Some(screen_dc)) };
        if dst_dc.is_invalid() {
            return Ok(None);
        }
        let _dst_dc_guard = MemDcGuard(dst_dc);

        let dst_bmp = unsafe { CreateCompatibleBitmap(screen_dc, dst_w as i32, dst_h as i32) };
        if dst_bmp.is_invalid() {
            return Ok(None);
        }
        let _dst_bmp_guard = GdiObjGuard(dst_bmp);
        let old_dst = unsafe { SelectObject(dst_dc, HGDIOBJ(dst_bmp.0)) };
        let _dst_sel_guard = SelectedObjGuard {
            dc: dst_dc,
            old: old_dst,
        };

        unsafe {
            let _ = SetStretchBltMode(dst_dc, HALFTONE);
            let _ = StretchBlt(
                dst_dc,
                0,
                0,
                dst_w as i32,
                dst_h as i32,
                Some(src_dc),
                0,
                0,
                win_w,
                win_h,
                SRCCOPY,
            );
        }

        let mut bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: dst_w as i32,
                biHeight: -(dst_h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bgra = vec![0u8; (dst_w * dst_h * 4) as usize];
        // SAFETY: Extracts downscaled top-down 32bpp pixels from `dst_bmp`.
        let lines = unsafe {
            GetDIBits(
                dst_dc,
                dst_bmp,
                0,
                dst_h,
                Some(bgra.as_mut_ptr().cast()),
                &mut bi,
                DIB_RGB_COLORS,
            )
        };
        if lines == 0 {
            return Ok(None);
        }

        let mut has_content = false;
        let mut rgba = Vec::with_capacity(bgra.len());
        for px in bgra.as_chunks::<4>().0 {
            if px[0] != 0 || px[1] != 0 || px[2] != 0 {
                has_content = true;
            }
            rgba.push(px[2]);
            rgba.push(px[1]);
            rgba.push(px[0]);
            rgba.push(255);
        }
        if !has_content {
            return Ok(None);
        }

        Ok(Some(IconBitmap {
            width: dst_w,
            height: dst_h,
            rgba,
        }))
    }

    fn input_blocked(&self) -> bool {
        session_locked() || secure_desktop_shown()
    }

    fn stay_awake(&self, screen_too: bool) {
        let screen = if screen_too {
            ES_DISPLAY_REQUIRED
        } else {
            EXECUTION_STATE(0)
        };
        // SAFETY: Without `ES_CONTINUOUS` it only resets the idle timers once.
        unsafe { SetThreadExecutionState(ES_SYSTEM_REQUIRED | screen) };
    }

    fn cursor_pos(&self) -> Option<(i32, i32)> {
        cursor_pos()
    }

    fn cover_cursor(&self, place: Option<(i32, i32)>) {
        crate::cursor_cover::cover_cursor(place);
    }

    fn cursor_shape(&self) -> Option<StreamCursor> {
        let mut info = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `cbSize` is set; both calls only read state.
        let has_mouse = unsafe {
            GetCursorInfo(&raw mut info).ok()?;
            GetSystemMetrics(SM_MOUSEPRESENT) != 0
        };
        // Windows also hides the cursor on a PC without a mouse, which says nothing about the app.
        if info.flags.0 == 0 && has_mouse {
            return Some(StreamCursor::Hidden);
        }
        if info.hCursor.is_invalid() {
            return Some(StreamCursor::System(ARROW_CURSOR));
        }
        let handle = info.hCursor.0 as usize;
        let mut last = self.last_cursor.lock().ok()?;
        if let Some((seen, shape)) = &*last
            && *seen == handle
        {
            return Some(shape.clone());
        }
        let shape = describe_cursor(info.hCursor).unwrap_or(StreamCursor::System(ARROW_CURSOR));
        *last = Some((handle, shape.clone()));
        Some(shape)
    }

    fn any_mouse_button_held(&self) -> bool {
        // SAFETY: Queries current asynchronous hardware/virtual state of mouse buttons safely.
        [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2]
            .iter()
            .any(|vk| (unsafe { GetAsyncKeyState(i32::from(vk.0)) } & (0x8000u16 as i16)) != 0)
    }

    fn active_drag_window(&self) -> Option<WindowId> {
        // Require the primary mouse button to remain physically held so missed END events never stick.
        // SAFETY: Queries hardware/virtual left button state safely.
        if (unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) } & (0x8000u16 as i16)) == 0 {
            DRAGGED_HWND.store(0, Ordering::Release);
            if let Ok(mut fb) = FALLBACK_DRAG.lock() {
                *fb = None;
            }
            return None;
        }

        let raw = DRAGGED_HWND.load(Ordering::Acquire);
        if raw != 0 {
            let hwnd = Self::to_hwnd(WindowId(raw));
            // SAFETY: Validates handle and skips windows owned by this process.
            let valid = unsafe {
                if !IsWindow(Some(hwnd)).as_bool() || !IsWindowVisible(hwnd).as_bool() {
                    DRAGGED_HWND.store(0, Ordering::Release);
                    false
                } else {
                    let mut pid = 0u32;
                    let _ = GetWindowThreadProcessId(hwnd, Some(&raw mut pid));
                    pid != 0 && pid != GetCurrentProcessId()
                }
            };
            if valid && !is_border_resize(hwnd) {
                return Some(WindowId(raw));
            }
            return None;
        }

        // Fallback for Chromium/Electron/Windows 11 custom titlebars that move via SetWindowPos
        // without emitting `EVENT_SYSTEM_MOVESIZESTART`.
        // SAFETY: Queries current foreground window handle and rect safely.
        let fg = unsafe { GetForegroundWindow() };
        if fg.is_invalid()
            || unsafe { !IsWindow(Some(fg)).as_bool() }
            || unsafe { !IsWindowVisible(fg).as_bool() }
            || unsafe { IsIconic(fg).as_bool() }
            || unsafe { IsZoomed(fg).as_bool() }
        {
            if let Ok(mut fb) = FALLBACK_DRAG.lock() {
                *fb = None;
            }
            return None;
        }
        let mut pid = 0u32;
        // SAFETY: Reads owning PID of foreground window.
        unsafe {
            let _ = GetWindowThreadProcessId(fg, Some(&raw mut pid));
            if pid == 0 || pid == GetCurrentProcessId() {
                return None;
            }
        }
        let mut wr = RECT::default();
        // SAFETY: Reads outer window bounds safely.
        if unsafe { GetWindowRect(fg, &raw mut wr) }.is_err() {
            return None;
        }
        let w = wr.right - wr.left;
        let h = wr.bottom - wr.top;
        if w <= 0 || h <= 0 {
            return None;
        }

        let hwnd_raw = Self::from_hwnd(fg).0 as usize;
        let mut fb = FALLBACK_DRAG.lock().ok()?;
        match *fb {
            Some((prev_hwnd, prev_l, prev_t, prev_w, prev_h, confirmed))
                if prev_hwnd == hwnd_raw && (confirmed || (prev_w == w && prev_h == h)) =>
            {
                // A confirmed drag survives a size change, such as leaving a snapped layout.
                let moved = (wr.left - prev_l).abs() >= 2 || (wr.top - prev_t).abs() >= 2;
                let now_confirmed = confirmed || moved;
                *fb = Some((hwnd_raw, wr.left, wr.top, w, h, now_confirmed));
                now_confirmed.then_some(WindowId(hwnd_raw as u64))
            }
            _ => {
                *fb = Some((hwnd_raw, wr.left, wr.top, w, h, false));
                None
            }
        }
    }

    fn active_own_drag_window(&self) -> Option<WindowId> {
        let raw = DRAGGED_HWND.load(Ordering::Acquire);
        if raw == 0 {
            return None;
        }
        let hwnd = Self::to_hwnd(WindowId(raw));
        // SAFETY: Key state and owner queries only.
        let ours = unsafe {
            let mut pid = 0u32;
            let _ = GetWindowThreadProcessId(hwnd, Some(&raw mut pid));
            (GetAsyncKeyState(i32::from(VK_LBUTTON.0)) as u16 & 0x8000) != 0
                && pid == GetCurrentProcessId()
        };
        (ours && !is_border_resize(hwnd)).then_some(WindowId(raw))
    }

    fn window_client_rect(&self, window_id: WindowId) -> Option<(i32, i32, i32, i32)> {
        let hwnd = Self::to_hwnd(window_id);
        let mut rc = RECT::default();
        let mut tl = POINT::default();
        // SAFETY: Queries client dimensions and screen-space top-left origin.
        unsafe {
            if !IsWindow(Some(hwnd)).as_bool() {
                return None;
            }
            if GetClientRect(hwnd, &raw mut rc).is_err()
                || !ClientToScreen(hwnd, &raw mut tl).as_bool()
            {
                return None;
            }
        }
        let w = rc.right - rc.left;
        let h = rc.bottom - rc.top;
        (w > 0 && h > 0).then_some((tl.x, tl.y, w, h))
    }

    fn window_capture_rect(&self, window_id: WindowId) -> Option<(i32, i32, i32, i32)> {
        let hwnd = Self::to_hwnd(window_id);
        // SAFETY: Validates handle before querying DWM extended frame bounds.
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            return None;
        }
        let mut rect = RECT::default();
        // SAFETY: Writes `RECT` from `DwmGetWindowAttribute(DWMWA_EXTENDED_FRAME_BOUNDS)`.
        let dwm_ok = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&raw mut rect).cast(),
                std::mem::size_of::<RECT>() as u32,
            )
            .is_ok()
        };
        if !dwm_ok || rect.right <= rect.left || rect.bottom <= rect.top {
            // SAFETY: Fallback to `GetWindowRect` when DWM bounds are unavailable.
            if unsafe { GetWindowRect(hwnd, &raw mut rect) }.is_err() {
                return None;
            }
        }
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;
        (w > 0 && h > 0).then_some((rect.left, rect.top, w, h))
    }

    fn is_foreground_window(&self, window_id: WindowId) -> bool {
        let hwnd = Self::to_hwnd(window_id);
        // A dialog of the app counts as the app: the app itself can't be used until it is closed.
        // SAFETY: Reads which window is in front and which one it belongs to.
        unsafe {
            let in_front = GetForegroundWindow();
            in_front == hwnd
                || (!in_front.is_invalid() && GetAncestor(in_front, GA_ROOTOWNER) == hwnd)
        }
    }

    fn cancel_drag_and_clamp(&self, window_id: WindowId) {
        DRAGGED_HWND.store(0, Ordering::Release);
        if let Ok(mut fb) = FALLBACK_DRAG.lock() {
            *fb = None;
        }
        let hwnd = Self::to_hwnd(window_id);
        // SAFETY: Cancels active OS move/size modal loop (bounded 50ms timeout) and keeps window titlebar reachable on host display.
        unsafe {
            if !IsWindow(Some(hwnd)).as_bool() {
                return;
            }
            let _ = SendMessageTimeoutW(
                hwnd,
                WM_CANCELMODE,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                50,
                None,
            );
            let mut wr = RECT::default();
            if GetWindowRect(hwnd, &raw mut wr).is_ok() {
                let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                let mut mi = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if GetMonitorInfoW(mon, &raw mut mi).as_bool() {
                    let w = (wr.right - wr.left).max(64);
                    let max_x = (mi.rcWork.right - w).max(mi.rcWork.left);
                    let max_y = (mi.rcWork.bottom - 48).max(mi.rcWork.top);
                    let clamped_x = wr.left.clamp(mi.rcWork.left, max_x);
                    let clamped_y = wr.top.clamp(mi.rcWork.top, max_y);
                    if clamped_x != wr.left || clamped_y != wr.top {
                        let _ = SetWindowPos(
                            hwnd,
                            None,
                            clamped_x,
                            clamped_y,
                            0,
                            0,
                            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
                        );
                    }
                }
            }
        }
    }
}

/// Whether the app behind `hwnd` handles messages right now. Windows only calls it hung after five
/// seconds, and until then every call that waits for the window waits for the app.
fn answers(hwnd: HWND) -> bool {
    // SAFETY: Sends a message that does nothing and gives up after the timeout.
    unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_NULL,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            ANSWER_TIMEOUT_MS,
            None,
        )
        .0 != 0
            || GetLastError() == ERROR_ACCESS_DENIED
    }
}

fn session_locked() -> bool {
    let mut raw = PWSTR::null();
    let mut len = 0;
    // SAFETY: Windows allocates the result, which is freed after reading. Its length is checked
    // before it is read as the struct that belongs to the class.
    unsafe {
        if WTSQuerySessionInformationW(
            None,
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &raw mut raw,
            &raw mut len,
        )
        .is_err()
        {
            return false;
        }
        let info = raw.0.cast::<WTSINFOEXW>();
        let locked = len as usize >= std::mem::size_of::<WTSINFOEXW>()
            && (*info).Level == 1
            && (*info).Data.WTSInfoExLevel1.SessionFlags == WTS_SESSIONSTATE_LOCK as i32;
        WTSFreeMemory(raw.0.cast());
        locked
    }
}

/// Windows shows administrator prompts and the sign-in screen on a desktop of their own, which
/// normal programs can't even open.
fn secure_desktop_shown() -> bool {
    // SAFETY: The handle is closed after its name was read into a buffer of the given size.
    unsafe {
        let desktop = match OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) {
            Ok(desktop) => desktop,
            Err(err) => return err.code() == ERROR_ACCESS_DENIED.to_hresult(),
        };
        let mut name = [0u16; 64];
        let read = GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            std::mem::size_of_val(&name) as u32,
            None,
        );
        let _ = CloseDesktop(desktop);
        read.is_ok() && !String::from_utf16_lossy(&name).starts_with("Default\0")
    }
}

/// Queries the current cursor position in virtual desktop coordinates.
pub fn cursor_pos() -> Option<(i32, i32)> {
    let mut pt = POINT::default();
    // SAFETY: Writes screen cursor coordinates into stack `POINT`.
    if unsafe { GetCursorPos(&mut pt) }.is_ok() {
        Some((pt.x, pt.y))
    } else {
        None
    }
}

unsafe extern "system" fn enum_monitors_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _clip: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let vec_ptr = lparam.0 as *mut Vec<MonitorRect>;
    if vec_ptr.is_null() {
        return BOOL(1);
    }

    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: `info` has valid `cbSize` set for `GetMonitorInfoW`.
    if unsafe { GetMonitorInfoW(hmonitor, (&raw mut info.monitorInfo).cast()) }.as_bool() {
        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        // SAFETY: Best-effort per-monitor DPI query; falls back to 96 DPI on failure.
        let dpi =
            if unsafe { GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }
                .is_ok()
                && dpi_x > 0
            {
                dpi_x
            } else {
                96
            };

        let raw_name = &info.szDevice;
        let nul_pos = raw_name
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(raw_name.len());
        let decoded = String::from_utf16_lossy(&raw_name[..nul_pos])
            .trim()
            .to_string();
        // SAFETY: `vec_ptr` points to a valid `Vec<MonitorRect>` on `list_monitors`'s stack frame.
        let list = unsafe { &mut *vec_ptr };
        let id = if decoded.is_empty() {
            format!("monitor-{}", list.len() + 1)
        } else {
            decoded
        };
        let rc = info.monitorInfo.rcMonitor;
        list.push(MonitorRect {
            id,
            x: rc.left,
            y: rc.top,
            width: (rc.right - rc.left).max(1),
            height: (rc.bottom - rc.top).max(1),
            dpi_scale: DpiScale::from_dpi(dpi),
        });
    }
    BOOL(1)
}

unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let vec_ptr = lparam.0 as *mut Vec<HWND>;
    if !vec_ptr.is_null() {
        // SAFETY: `vec_ptr` points to a valid `Vec<HWND>` on `list_windows`'s stack frame.
        unsafe { (*vec_ptr).push(hwnd) };
    }
    BOOL(1)
}

fn inspect_alt_tab_candidate(hwnd: HWND) -> Option<(String, String, bool)> {
    // Layer 1: Visibility & non-empty window title.
    // SAFETY: `IsWindowVisible` is safe for any enumerated `HWND`.
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
        return None;
    }

    let title = read_window_title(hwnd);
    if title.is_empty() || title == "yestkvm Task Switcher" {
        return None;
    }

    // Layer 2: Root owner / last active popup chain.
    // SAFETY: Walks owner -> last visible active popup per standard Windows Alt+Tab rules.
    let matches_root_popup = unsafe {
        let mut walk = GetAncestor(hwnd, GA_ROOTOWNER);
        let mut tries = 0u32;
        while tries < 32 {
            let popup = GetLastActivePopup(walk);
            if popup.is_invalid() || popup == walk {
                break;
            }
            if IsWindowVisible(popup).as_bool() {
                walk = popup;
                break;
            }
            walk = popup;
            tries += 1;
        }
        walk == hwnd
    };

    // Layer 3: Extended window style (exclude tool windows & non-activating overlays).
    // SAFETY: Reads window extended style bits.
    let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
    let is_tool_window = (ex_style & WS_EX_TOOLWINDOW.0 as isize) != 0;
    let is_app_window = (ex_style & WS_EX_APPWINDOW.0 as isize) != 0;
    let is_no_activate = (ex_style & WS_EX_NOACTIVATE.0 as isize) != 0;

    // Layer 4: DWM cloaking (filters hidden UWP `ApplicationFrameWindow` & other Virtual Desktops).
    let mut cloaked: u32 = 0;
    // SAFETY: Writes 4-byte `u32` into `cloaked`.
    let dwm_ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    }
    .is_ok();
    if !dwm_ok {
        cloaked = 0;
    }

    let flags = AltTabCandidateFlags {
        visible: true,
        has_title: true,
        matches_root_popup,
        is_tool_window,
        is_app_window,
        is_no_activate,
        cloaked,
    };
    if !passes_alt_tab_filter(flags) {
        return None;
    }

    let (app_name, is_elevated) = match query_window_process_info(hwnd) {
        Some((exe_path, elev)) => (exe_stem_or_default(&exe_path), elev),
        None => ("System".into(), false),
    };

    Some((title, app_name, is_elevated))
}

fn read_window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 512];
    // `GetWindowTextW` asks our own windows and waits until their thread answers.
    // SAFETY: Writes UTF-16 title bounded by `buf.len()`.
    let len = unsafe { InternalGetWindowText(hwnd, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    one_line(&String::from_utf16_lossy(&buf[..len as usize]))
}

/// Some pages put line breaks in their title. Windows shows those on one line, and so do we.
fn one_line(title: &str) -> String {
    title.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn exe_stem_or_default(exe_path: &str) -> String {
    Path::new(exe_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Application")
        .to_string()
}

fn query_window_process_info(hwnd: HWND) -> Option<(String, bool)> {
    let mut pid = 0u32;
    // SAFETY: Queries owning process ID.
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 {
        return None;
    }

    // SAFETY: Opens limited query handle to inspect exe path and elevation token.
    let proc_res = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) };
    let proc_handle = match proc_res {
        Ok(h) => HandleGuard(h),
        Err(err) => {
            if err.code() == ERROR_ACCESS_DENIED.to_hresult() {
                return Some(("ElevatedApp".into(), true));
            }
            return None;
        }
    };

    let mut path_buf = [0u16; 520];
    let mut path_len = path_buf.len() as u32;
    // SAFETY: Queries Win32 image path into `path_buf`.
    let exe_path = if unsafe {
        QueryFullProcessImageNameW(
            proc_handle.0,
            PROCESS_NAME_WIN32,
            PWSTR(path_buf.as_mut_ptr()),
            &mut path_len,
        )
    }
    .is_ok()
    {
        String::from_utf16_lossy(&path_buf[..path_len as usize])
    } else {
        String::new()
    };

    let elevated = is_process_handle_elevated(proc_handle.0).unwrap_or(false);
    Some((exe_path, elevated))
}

fn is_current_process_elevated() -> bool {
    // SAFETY: Returns pseudo-handle to current process (does not require `CloseHandle`).
    let current = unsafe { GetCurrentProcess() };
    is_process_handle_elevated(current).unwrap_or(false)
}

fn is_process_handle_elevated(proc_handle: HANDLE) -> Option<bool> {
    let mut token = HANDLE::default();
    // SAFETY: Opens process token for elevation query.
    if unsafe { OpenProcessToken(proc_handle, TOKEN_QUERY, &mut token) }.is_err() {
        return None;
    }
    let _token_guard = HandleGuard(token);

    let mut elevation = TOKEN_ELEVATION::default();
    let mut ret_len = 0u32;
    // SAFETY: Reads `TOKEN_ELEVATION` struct from `GetTokenInformation`.
    if unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&raw mut elevation).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
    }
    .is_ok()
    {
        Some(elevation.TokenIsElevated != 0)
    } else {
        None
    }
}

fn query_borrowed_window_icon(hwnd: HWND) -> Option<HICON> {
    // Freeze-proof icon query: ALWAYS `SendMessageTimeoutW` (`SMTO_ABORTIFHUNG`, 50 ms), never `SendMessageW`.
    for icon_kind in [ICON_BIG, ICON_SMALL2, ICON_SMALL] {
        let mut result: usize = 0;
        // SAFETY: Timeout-bounded icon message to `hwnd`.
        let ok = unsafe {
            SendMessageTimeoutW(
                hwnd,
                WM_GETICON,
                WPARAM(icon_kind as usize),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                ICON_TIMEOUT_MS,
                Some(&mut result),
            )
        };
        if ok.0 != 0 && result != 0 {
            return Some(HICON(result as *mut core::ffi::c_void));
        }
    }

    for index in [GCLP_HICON, GCLP_HICONSM] {
        // SAFETY: Reads window class icon handle.
        let val = unsafe { GetClassLongPtrW(hwnd, index) };
        if val != 0 {
            return Some(HICON(val as *mut core::ffi::c_void));
        }
    }

    None
}

fn extract_exe_shell_icon(exe_path: &str) -> Option<OwnedIconGuard> {
    if exe_path.is_empty() {
        return None;
    }
    let wide: Vec<u16> = exe_path.encode_utf16().chain(std::iter::once(0)).collect();
    let mut shfi = SHFILEINFOW::default();
    // SAFETY: Reads large icon handle from executable file on disk.
    let res = unsafe {
        SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&mut shfi),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON,
        )
    };
    if res != 0 && !shfi.hIcon.is_invalid() {
        Some(OwnedIconGuard(shfi.hIcon))
    } else {
        None
    }
}

/// Reads a GDI bitmap as top-down 32bpp BGRA.
fn read_bitmap(bitmap: HBITMAP) -> Option<(u32, u32, Vec<u8>)> {
    if bitmap.is_invalid() {
        return None;
    }
    let mut bmp = BITMAP::default();
    // SAFETY: Inspects bitmap dimensions.
    let obj_bytes = unsafe {
        GetObjectW(
            bitmap.into(),
            std::mem::size_of::<BITMAP>() as i32,
            Some((&raw mut bmp).cast()),
        )
    };
    if obj_bytes == 0 || bmp.bmWidth <= 0 || bmp.bmHeight <= 0 {
        return None;
    }
    let (width, height) = (bmp.bmWidth as u32, bmp.bmHeight as u32);
    // SAFETY: Screen DC released by the guard.
    let dc = DcGuard(unsafe { GetDC(None) });
    if dc.0.is_invalid() {
        return None;
    }
    let mut bi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            biHeight: -(height as i32), // top-down scanlines
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bgra = vec![0u8; (width * height * 4) as usize];
    // SAFETY: `bgra` holds exactly the requested scanlines.
    let lines = unsafe {
        GetDIBits(
            dc.0,
            bitmap,
            0,
            height,
            Some(bgra.as_mut_ptr().cast()),
            &mut bi,
            DIB_RGB_COLORS,
        )
    };
    (lines != 0).then_some((width, height, bgra))
}

/// Pixels of a color icon or cursor.
fn color_pixels(info: &ICONINFO) -> Option<(u32, u32, Vec<u8>)> {
    let (width, height, mut bgra) = read_bitmap(info.hbmColor)?;
    // Legacy 24-bit color icons have zeroed alpha bytes; restore opacity from `hbmMask`.
    if bgra.as_chunks::<4>().0.iter().all(|px| px[3] == 0) {
        let mask = read_bitmap(info.hbmMask)
            .filter(|(w, h, _)| (*w, *h) == (width, height))
            .map(|(_, _, mask)| mask);
        for (i, px) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px[3] = match &mask {
                Some(m) if m[i * 4] != 0 => 0,
                _ => 255,
            };
        }
    }
    Some((width, height, bgra))
}

/// Pixels of a black and white cursor, whose mask holds the AND half above the XOR half.
fn mono_pixels(info: &ICONINFO) -> Option<(u32, u32, Vec<u8>)> {
    let (width, double, mask) = read_bitmap(info.hbmMask)?;
    let height = double / 2;
    let (and, xor) = mask.split_at((width * height * 4) as usize);
    let bgra = and
        .as_chunks::<4>()
        .0
        .iter()
        .zip(xor.as_chunks::<4>().0)
        .flat_map(|(and, xor)| match (and[0] != 0, xor[0] != 0) {
            (false, false) => [0, 0, 0, 255],
            (false, true) => [255, 255, 255, 255],
            (true, false) => [0, 0, 0, 0],
            // Inverts what is below it, which a plain image cannot do.
            (true, true) => [0, 0, 0, 255],
        })
        .collect();
    Some((width, height, bgra))
}

/// The number of a standard cursor, or the pixels of one the app made.
fn describe_cursor(cursor: HCURSOR) -> Option<StreamCursor> {
    for id in SYSTEM_CURSORS {
        // SAFETY: Standard cursors are shared, so the same handle is returned in every process.
        let standard = unsafe { LoadCursorW(None, PCWSTR(id as usize as *const u16)) };
        if standard.is_ok_and(|s| s == cursor) {
            return Some(StreamCursor::System(id));
        }
    }
    let mut info = ICONINFO::default();
    // SAFETY: The bitmaps it returns are owned by the guards below.
    unsafe { GetIconInfo(HICON(cursor.0), &mut info) }.ok()?;
    let _color_guard = GdiObjGuard(info.hbmColor);
    let _mask_guard = GdiObjGuard(info.hbmMask);
    let (width, height, bgra) = if info.hbmColor.is_invalid() {
        mono_pixels(&info)?
    } else {
        color_pixels(&info)?
    };
    let max = u32::from(MAX_CURSOR_SIZE);
    if width == 0 || height == 0 || width > max || height > max {
        return None;
    }
    Some(StreamCursor::Image {
        width: width as u16,
        height: height as u16,
        hot_x: info.xHotspot.min(width - 1) as u16,
        hot_y: info.yHotspot.min(height - 1) as u16,
        bgra,
    })
}

fn extract_hicon_bitmap(hicon: HICON) -> Option<IconBitmap> {
    let mut icon_info = ICONINFO::default();
    // SAFETY: Extracts color/mask bitmaps from valid `HICON`.
    if unsafe { GetIconInfo(hicon, &mut icon_info) }.is_err() {
        return None;
    }
    let _color_guard = GdiObjGuard(icon_info.hbmColor);
    let _mask_guard = GdiObjGuard(icon_info.hbmMask);

    let (width, height, bgra) = color_pixels(&icon_info)?;
    bgra_to_rgba_scaled(&bgra, width, height, width.max(height).min(MAX_ICON_SIZE))
}

fn epoch_millis_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

type FallbackDragState = (usize, i32, i32, i32, i32, bool);

static WATCHER_TX: AtomicPtr<flume::Sender<WindowChangeEvent>> =
    AtomicPtr::new(std::ptr::null_mut());
static DRAGGED_HWND: AtomicU64 = AtomicU64::new(0);
/// Window rectangle when the current move or resize began.
static DRAG_START: Mutex<Option<(i32, i32, i32, i32)>> = Mutex::new(None);

fn window_rect(hwnd: HWND) -> Option<(i32, i32, i32, i32)> {
    let mut r = RECT::default();
    // SAFETY: Reads the rectangle into a local.
    unsafe { GetWindowRect(hwnd, &raw mut r) }
        .is_ok()
        .then_some((r.left, r.top, r.right, r.bottom))
}

/// Windows reports moving and resizing with the same event.
fn is_border_resize(hwnd: HWND) -> bool {
    let start = DRAG_START.lock().ok().and_then(|s| *s);
    match (start, window_rect(hwnd)) {
        (Some(start), Some(now)) => resized_by_border(start, now),
        _ => false,
    }
}

/// Resizing changes the size but leaves one side fixed on each axis; moving does not.
fn resized_by_border(start: (i32, i32, i32, i32), now: (i32, i32, i32, i32)) -> bool {
    let size = |r: (i32, i32, i32, i32)| (r.2 - r.0, r.3 - r.1);
    size(start) != size(now)
        && (start.0 == now.0 || start.2 == now.2)
        && (start.1 == now.1 || start.3 == now.3)
}
static FALLBACK_DRAG: Mutex<Option<FallbackDragState>> = Mutex::new(None);

/// Event-driven Win32 window change watcher (`SetWinEventHook` on a lightweight `GetMessageW` thread).
pub struct WindowsWindowWatcher {
    thread_id: Arc<AtomicU32>,
    worker: Option<JoinHandle<()>>,
}

impl WindowsWindowWatcher {
    pub fn start() -> Result<(Self, flume::Receiver<WindowChangeEvent>), WindowMgrError> {
        let (tx, rx) = flume::unbounded();
        let (init_tx, init_rx) = flume::bounded::<Result<(), String>>(1);
        let thread_id = Arc::new(AtomicU32::new(0));
        let tid_clone = Arc::clone(&thread_id);

        let worker = std::thread::Builder::new()
            .name("yestkvm-winevent-watcher".into())
            .spawn(move || {
                let boxed = Box::new(tx);
                let ptr = Box::into_raw(boxed);
                if WATCHER_TX
                    .compare_exchange(
                        std::ptr::null_mut(),
                        ptr,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_err()
                {
                    // SAFETY: `ptr` was just created locally and never published.
                    unsafe { drop(Box::from_raw(ptr)) };
                    let _ = init_tx.send(Err("another WindowsWindowWatcher is active".into()));
                    return;
                }

                // SAFETY: Installs targeted out-of-context WinEvent hooks skipping high-frequency location spam.
                let fg_hook = unsafe {
                    SetWinEventHook(
                        EVENT_SYSTEM_FOREGROUND,
                        EVENT_SYSTEM_FOREGROUND,
                        None,
                        Some(win_event_proc),
                        0,
                        0,
                        WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                    )
                };
                let obj_hook = unsafe {
                    SetWinEventHook(
                        EVENT_OBJECT_CREATE,
                        EVENT_OBJECT_HIDE,
                        None,
                        Some(win_event_proc),
                        0,
                        0,
                        WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                    )
                };
                let name_hook = unsafe {
                    SetWinEventHook(
                        EVENT_OBJECT_NAMECHANGE,
                        EVENT_OBJECT_NAMECHANGE,
                        None,
                        Some(win_event_proc),
                        0,
                        0,
                        WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                    )
                };
                let drag_hook = unsafe {
                    SetWinEventHook(
                        EVENT_SYSTEM_MOVESIZESTART,
                        EVENT_SYSTEM_MOVESIZEEND,
                        None,
                        Some(win_event_proc),
                        0,
                        0,
                        // Our own viewer windows can be dragged back, so they count too.
                        WINEVENT_OUTOFCONTEXT,
                    )
                };

                struct WatcherHooks(HWINEVENTHOOK, HWINEVENTHOOK, HWINEVENTHOOK, HWINEVENTHOOK);
                impl Drop for WatcherHooks {
                    fn drop(&mut self) {
                        // SAFETY: Unhooks all targeted WinEvent hooks on exit.
                        unsafe {
                            for h in [self.0, self.1, self.2, self.3] {
                                if !h.is_invalid() {
                                    let _ = UnhookWinEvent(h);
                                }
                            }
                        }
                    }
                }
                let _hooks = WatcherHooks(fg_hook, obj_hook, name_hook, drag_hook);

                // SAFETY: Reads current thread ID for `PostThreadMessageW(WM_QUIT)`.
                let tid = unsafe { GetCurrentThreadId() };
                tid_clone.store(tid, Ordering::Release);
                let _ = init_tx.send(Ok(()));

                let mut msg = MSG::default();
                loop {
                    // SAFETY: Blocking `GetMessageW` delivers `SetWinEventHook` callbacks.
                    let status = unsafe { GetMessageW(&mut msg, None, 0, 0) };
                    if status.0 <= 0 {
                        break;
                    }
                    // SAFETY: Standard Win32 message dispatch.
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }

                drop(_hooks);
                DRAGGED_HWND.store(0, Ordering::Release);
                WATCHER_TX.store(std::ptr::null_mut(), Ordering::Release);
                // SAFETY: Hooks are unhooked and `WATCHER_TX` is null.
                unsafe { drop(Box::from_raw(ptr)) };
                tid_clone.store(0, Ordering::Release);
            })
            .map_err(|e| WindowMgrError::Backend(format!("spawn WinEvent watcher: {e}")))?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok((
                Self {
                    thread_id,
                    worker: Some(worker),
                },
                rx,
            )),
            Ok(Err(msg)) => {
                let _ = worker.join();
                Err(WindowMgrError::Backend(msg))
            }
            Err(_) => {
                let _ = worker.join();
                Err(WindowMgrError::Backend(
                    "WinEvent watcher failed to initialize".into(),
                ))
            }
        }
    }

    pub fn stop(&mut self) {
        let tid = self.thread_id.swap(0, Ordering::AcqRel);
        if tid != 0 {
            // SAFETY: Signals blocking `GetMessageW` loop to exit.
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for WindowsWindowWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    if hwnd.is_invalid() {
        return;
    }
    if event == EVENT_SYSTEM_MOVESIZESTART {
        if let Ok(mut start) = DRAG_START.lock() {
            *start = window_rect(hwnd);
        }
        DRAGGED_HWND.store(WindowsWindowManager::from_hwnd(hwnd).0, Ordering::Release);
        return;
    } else if event == EVENT_SYSTEM_MOVESIZEEND {
        DRAGGED_HWND.store(0, Ordering::Release);
        return;
    }
    // `OBJID_WINDOW == 0`: ignore child/caret/scrollbar sub-object noise.
    if id_object != 0 {
        return;
    }
    let tx_ptr = WATCHER_TX.load(Ordering::Acquire);
    if tx_ptr.is_null() {
        return;
    }
    // SAFETY: `tx_ptr` lives until after `UnhookWinEvent` completes.
    let tx = unsafe { &*tx_ptr };
    if event == EVENT_SYSTEM_FOREGROUND {
        let _ = tx.try_send(WindowChangeEvent::ForegroundChanged(
            WindowsWindowManager::from_hwnd(hwnd),
        ));
    } else if matches!(
        event,
        EVENT_OBJECT_CREATE
            | EVENT_OBJECT_DESTROY
            | EVENT_OBJECT_SHOW
            | EVENT_OBJECT_HIDE
            | EVENT_OBJECT_NAMECHANGE
    ) {
        let _ = tx.try_send(WindowChangeEvent::WindowListChanged);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, PM_REMOVE, WS_EX_TOPMOST, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };
    use windows::core::w;

    /// Opens a window whose thread answers for `answers`, hangs for `hangs` and then closes it.
    fn window_that_hangs(answers: Duration, hangs: Duration) -> WindowId {
        let (tx, rx) = flume::bounded(1);
        std::thread::spawn(move || {
            // SAFETY: Creates, pumps and destroys a window on this one thread.
            unsafe {
                let hwnd = CreateWindowExW(
                    WS_EX_TOPMOST,
                    w!("STATIC"),
                    w!("Yest KVM test: hangs"),
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    40,
                    40,
                    320,
                    120,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();
                tx.send(WindowsWindowManager::from_hwnd(hwnd)).unwrap();
                let pump = |time: Duration| {
                    let start = Instant::now();
                    let mut msg = MSG::default();
                    while start.elapsed() < time {
                        while PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                            DispatchMessageW(&raw const msg);
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                };
                pump(answers);
                std::thread::sleep(hangs);
                pump(Duration::from_millis(500));
                let _ = DestroyWindow(hwnd);
            }
        });
        rx.recv().unwrap()
    }

    /// This runs in the loop that also moves the mouse.
    #[test]
    #[ignore = "takes the focus for 3 seconds: cargo test -p kvm-window-mgr -- --ignored app_that_hangs"]
    fn focusing_an_app_that_hangs_does_not_hold_up_the_mouse() {
        let mgr = WindowsWindowManager::new(PeerId([1; 32]), "test");
        let settle = Duration::from_millis(300);
        let window = window_that_hangs(settle, Duration::from_secs(2));
        std::thread::sleep(settle + Duration::from_millis(100));

        let start = Instant::now();
        let result = mgr.focus_window(window);
        let to_it = start.elapsed();

        // Away from it again, while it still hangs in front.
        let other = window_that_hangs(Duration::from_secs(2), Duration::ZERO);
        let start = Instant::now();
        let away = mgr.focus_window(other);
        let from_it = start.elapsed();
        println!("to it: {result:?} in {to_it:?}, away: {away:?} in {from_it:?}");
        std::thread::sleep(Duration::from_secs(3));

        assert!(to_it < Duration::from_millis(400), "took {to_it:?}");
        assert!(from_it < Duration::from_millis(400), "took {from_it:?}");
        assert_eq!(away.unwrap(), FocusResult::Focused);
    }

    /// Prints for 20 seconds whether the lock screen or an administrator prompt is up.
    #[test]
    #[ignore = "to look at: cargo test -p kvm-window-mgr -- --ignored --nocapture input_blocked"]
    fn shows_input_blocked() {
        for _ in 0..40 {
            let started = std::time::Instant::now();
            let state = (session_locked(), secure_desktop_shown());
            println!("(locked, prompt) = {state:?}, took {:?}", started.elapsed());
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    }

    #[test]
    fn line_breaks_in_a_title_become_spaces() {
        assert_eq!(
            one_line(" First line\r\n\n Second  - App "),
            "First line Second - App"
        );
        assert_eq!(one_line("Docs - Edited"), "Docs - Edited");
    }

    #[test]
    fn cursors_are_sent_by_number_or_as_pixels() {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateCursor, DestroyCursor, IDC_HAND, IDC_IBEAM, LoadCursorW,
        };
        // SAFETY: Standard cursors are shared and must not be freed.
        let (text, hand) = unsafe { (LoadCursorW(None, IDC_IBEAM), LoadCursorW(None, IDC_HAND)) };
        assert_eq!(
            super::describe_cursor(text.unwrap()),
            Some(StreamCursor::System(32513))
        );
        assert_eq!(
            super::describe_cursor(hand.unwrap()),
            Some(StreamCursor::System(32649))
        );

        // Top row black, second row white, the rest see-through.
        let mut and = [0xFFu8; 128];
        let mut xor = [0u8; 128];
        and[..8].fill(0);
        xor[4..8].fill(0xFF);
        // SAFETY: Both planes are 32x32 at one bit per pixel.
        let own =
            unsafe { CreateCursor(None, 5, 7, 32, 32, and.as_ptr().cast(), xor.as_ptr().cast()) }
                .unwrap();
        let shape = super::describe_cursor(own);
        // SAFETY: Created above.
        unsafe {
            let _ = DestroyCursor(own);
        }
        let Some(StreamCursor::Image {
            width: 32,
            height: 32,
            hot_x: 5,
            hot_y: 7,
            bgra,
        }) = shape
        else {
            panic!("unexpected cursor: {shape:?}");
        };
        let row = |y: usize| bgra[y * 32 * 4..][..4].to_vec();
        assert_eq!(row(0), [0, 0, 0, 255]);
        assert_eq!(row(1), [255, 255, 255, 255]);
        assert_eq!(row(2), [0, 0, 0, 0]);
    }

    #[test]
    fn border_resize_is_not_a_window_drag() {
        let start = (100, 100, 900, 700);
        assert!(!super::resized_by_border(start, start));
        assert!(!super::resized_by_border(start, (400, 180, 1200, 780)));
        assert!(super::resized_by_border(start, (100, 100, 1400, 700)));
        assert!(super::resized_by_border(start, (0, 100, 900, 700)));
        // Dragging a maximized window restores its smaller size.
        assert!(!super::resized_by_border(
            (-8, -8, 1928, 1048),
            (500, 20, 1300, 620)
        ));
    }

    #[test]
    fn windows_window_manager_lists_without_hanging() {
        let mgr = WindowsWindowManager::default();
        let list = mgr.list_windows().expect("EnumWindows succeeds");
        for win in list.iter().take(3) {
            let _ = mgr.extract_icon(win.window_id);
        }
        let monitors = mgr.list_monitors().expect("EnumDisplayMonitors succeeds");
        for mon in monitors {
            assert!(mon.width > 0);
            assert!(mon.height > 0);
            assert!(mon.dpi_scale.0 >= 50);
        }
    }
}
