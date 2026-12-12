//! Windows window manager backend stub (Phase 1B).
//!
//! Planned Win32 implementation:
//! - Event-driven updates via `SetWinEventHook` + 4-layer `EnumWindows` filtering
//!   (`IsWindowVisible`, root-owner/last-active-popup chain, `!WS_EX_TOOLWINDOW`,
//!   `DwmGetWindowAttribute(DWMWA_CLOAKED) == 0`).
//! - Freeze-proof icon extraction via `SendMessageTimeoutW` -> `GetClassLongPtrW` -> `SHGetFileInfoW`.
//! - Reliable foreground escalation (`ShowWindow(SW_RESTORE)` + `AttachThreadInput` +
//!   `BringWindowToTop` + `SetForegroundWindow`) with UIPI elevation detection.

use crate::{FocusResult, IconBitmap, WindowManager, WindowMgrError};
use kvm_core::{WindowId, WindowInfo};
use windows::Win32::Foundation::HWND;

#[derive(Default)]
pub struct WindowsWindowManager;

impl WindowsWindowManager {
    pub fn new() -> Self {
        Self
    }

    pub const fn to_hwnd(window_id: WindowId) -> HWND {
        HWND(window_id.0 as usize as *mut core::ffi::c_void)
    }
}

impl WindowManager for WindowsWindowManager {
    fn list_windows(&self) -> Result<Vec<WindowInfo>, WindowMgrError> {
        Err(WindowMgrError::Backend(
            "Windows EnumWindows + DWMWA_CLOAKED enumeration lands in Phase 1B".into(),
        ))
    }

    fn extract_icon(&self, _window_id: WindowId) -> Result<Option<IconBitmap>, WindowMgrError> {
        Err(WindowMgrError::Backend(
            "Windows SendMessageTimeoutW icon extraction lands in Phase 1B".into(),
        ))
    }

    fn focus_window(&self, _window_id: WindowId) -> Result<FocusResult, WindowMgrError> {
        Err(WindowMgrError::Backend(
            "Windows SetForegroundWindow escalation lands in Phase 1B".into(),
        ))
    }
}
