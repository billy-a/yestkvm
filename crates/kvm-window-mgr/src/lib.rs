pub mod mock;

#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(target_os = "macos")]
pub mod macos;

use kvm_core::{WindowId, WindowInfo};
use thiserror::Error;

/// Result of attempting to bring a target window to the foreground.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum FocusResult {
    Focused,
    /// Target belongs to an elevated (Administrator/UAC) process blocked by Windows UIPI.
    ElevatedDenied,
    /// macOS cross-Space focus transition is in progress asynchronously.
    CrossSpacePending,
    NotFound,
}

/// Normalized RGBA icon bitmap extracted from an OS window or executable.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IconBitmap {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Debug, Error)]
pub enum WindowMgrError {
    #[error("window manager backend error: {0}")]
    Backend(String),
}

/// OS-agnostic contract for enumerating active Alt+Tab windows, extracting icons, and focusing windows.
pub trait WindowManager: Send + Sync {
    fn list_windows(&self) -> Result<Vec<WindowInfo>, WindowMgrError>;

    fn extract_icon(&self, window_id: WindowId) -> Result<Option<IconBitmap>, WindowMgrError>;

    fn focus_window(&self, window_id: WindowId) -> Result<FocusResult, WindowMgrError>;
}
