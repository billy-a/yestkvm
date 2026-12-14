//! macOS window manager backend (`AXUIElement` Accessibility-first, Phase 2).
//!
//! Enumerates windows and bundle icons via macOS Accessibility APIs without requiring Screen
//! Recording permission, uses 3x `kAXMainAttribute` retries for Electron/Qt apps, and prepares
//! multi-monitor display metadata via `CGDisplay` APIs.

use crate::macos_logic::{
    MacosElectronRetryPolicy, MacosPermissions, MacosShortcutMode, SecureInputDecision,
    evaluate_secure_input,
};
use crate::{FocusResult, IconBitmap, WindowManager, WindowMgrError};
use kvm_core::{MonitorRect, WindowId, WindowInfo};

#[derive(Debug, Default)]
pub struct MacosWindowManager {
    permissions: MacosPermissions,
    retry_policy: MacosElectronRetryPolicy,
    shortcut_mode: MacosShortcutMode,
}

impl MacosWindowManager {
    pub fn with_permissions(permissions: MacosPermissions) -> Self {
        Self {
            permissions,
            retry_policy: MacosElectronRetryPolicy::default(),
            shortcut_mode: MacosShortcutMode::default(),
        }
    }

    pub const fn permissions(&self) -> MacosPermissions {
        self.permissions
    }

    pub const fn retry_policy(&self) -> MacosElectronRetryPolicy {
        self.retry_policy
    }

    pub const fn shortcut_mode(&self) -> MacosShortcutMode {
        self.shortcut_mode
    }

    pub const fn check_secure_input(&self, active: bool) -> SecureInputDecision {
        evaluate_secure_input(active)
    }
}

impl WindowManager for MacosWindowManager {
    fn list_windows(&self) -> Result<Vec<WindowInfo>, WindowMgrError> {
        if !self
            .permissions
            .can_enumerate_windows_without_screen_recording()
        {
            return Err(WindowMgrError::Backend(
                self.permissions.missing_permissions_guidance().join(" "),
            ));
        }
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
        Err(WindowMgrError::Backend(format!(
            "macOS AXUIElement focus escalation (max {} retries) lands in Phase 2",
            self.retry_policy.max_attempts
        )))
    }

    fn list_monitors(&self) -> Result<Vec<MonitorRect>, WindowMgrError> {
        Err(WindowMgrError::Backend(
            "macOS CGDisplay monitor enumeration lands in Phase 2".into(),
        ))
    }
}
