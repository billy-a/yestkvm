//! macOS window manager backend stub (`AXUIElement`, Phase 2).
//!
//! Uses Accessibility API (`AXUIElement`) for app icon + window title + peer name without
//! requiring Screen Recording permission, plus 3x `kAXMainAttribute` retry for Electron/Qt
//! apps and optional SkyLight cross-Space focus.

use crate::{FocusResult, IconBitmap, WindowManager, WindowMgrError};
use kvm_core::{WindowId, WindowInfo};

#[derive(Default)]
pub struct MacosWindowManager;

impl WindowManager for MacosWindowManager {
    fn list_windows(&self) -> Result<Vec<WindowInfo>, WindowMgrError> {
        Err(WindowMgrError::Backend(
            "macOS AXUIElement enumeration lands in Phase 2".into(),
        ))
    }

    fn extract_icon(&self, _window_id: WindowId) -> Result<Option<IconBitmap>, WindowMgrError> {
        Err(WindowMgrError::Backend(
            "macOS bundle icon lookup lands in Phase 2".into(),
        ))
    }

    fn focus_window(&self, _window_id: WindowId) -> Result<FocusResult, WindowMgrError> {
        Err(WindowMgrError::Backend(
            "macOS AXUIElement focus escalation lands in Phase 2".into(),
        ))
    }
}
