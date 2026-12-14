//! Platform-independent macOS Phase 2 readiness policies & retry state machines.
//!
//! Kept unconditionally compiled so Windows, macOS, and Linux CI verify all Accessibility-first
//! enumeration, Electron/Qt 3x `kAXMainAttribute` retry, `Option+Tab` default hotkey, and
//! Secure Input pause behaviors continuously.

/// Maximum `kAXMainAttribute` + `AXRaise` attempts for Electron/Chromium/Qt windows on macOS.
pub const MACOS_ELECTRON_MAX_ATTEMPTS: u8 = 3;

/// macOS TCC privacy permissions inspected at daemon/UI startup.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct MacosPermissions {
    pub accessibility_granted: bool,
    pub input_monitoring_granted: bool,
    /// Intentionally optional: yestkvm uses `AXUIElement` + bundle icons, avoiding Screen Recording.
    pub screen_recording_granted: bool,
}

impl MacosPermissions {
    /// Returns true when active windows and app icons can be listed without Screen Recording TCC.
    pub const fn can_enumerate_windows_without_screen_recording(&self) -> bool {
        self.accessibility_granted
    }

    /// Returns true when global `CGEventTap` capture can run safely.
    pub const fn can_capture_global_input(&self) -> bool {
        self.accessibility_granted && self.input_monitoring_granted
    }

    /// Returns concise onboarding instructions without ever demanding Screen Recording permission.
    pub fn missing_permissions_guidance(&self) -> Vec<&'static str> {
        let mut msgs = Vec::new();
        if !self.accessibility_granted {
            msgs.push(
                "Enable Accessibility in System Settings -> Privacy & Security -> Accessibility.",
            );
        }
        if !self.input_monitoring_granted {
            msgs.push("Enable Input Monitoring in System Settings -> Privacy & Security -> Input Monitoring.");
        }
        msgs
    }
}

/// Default macOS switcher shortcut policy (`Option+Tab` avoids conflicting with Dock `Cmd+Tab`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum MacosShortcutMode {
    #[default]
    OptionTabDefault,
    CmdTabOverride,
}

/// Action taken when macOS reports Secure Input (`EnableSecureEventInput` in password fields/terminals).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SecureInputDecision {
    AllowCapture,
    PauseForwarding,
}

/// Evaluates whether keyboard/mouse forwarding should yield while macOS Secure Input is active.
pub const fn evaluate_secure_input(secure_input_active: bool) -> SecureInputDecision {
    if secure_input_active {
        SecureInputDecision::PauseForwarding
    } else {
        SecureInputDecision::AllowCapture
    }
}

/// Single attempt status when calling macOS `AXUIElementSetAttributeValue(kAXMainAttribute)` + `AXRaise`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum MacosAttemptResult {
    Raised,
    CrossSpace,
    NotReady,
}

/// Final outcome after applying the Electron/Qt 3-attempt focus escalation policy.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum MacosFocusOutcome {
    Focused { attempts: u8 },
    CrossSpacePending,
    ExhaustedRetries { attempts: u8 },
}

/// Retry policy for Chromium/Electron and Qt apps that ignore single-shot `AXRaise`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct MacosElectronRetryPolicy {
    pub max_attempts: u8,
}

impl Default for MacosElectronRetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: MACOS_ELECTRON_MAX_ATTEMPTS,
        }
    }
}

impl MacosElectronRetryPolicy {
    /// Invokes `raise_once(attempt_index)` up to `max_attempts` times until focus succeeds or
    /// macOS reports an asynchronous Mission Control Space transition.
    pub fn run_focus_retry<F>(max_attempts: u8, mut raise_once: F) -> MacosFocusOutcome
    where
        F: FnMut(u8) -> MacosAttemptResult,
    {
        let limit = max_attempts.max(1);
        for attempt in 1..=limit {
            match raise_once(attempt) {
                MacosAttemptResult::Raised => {
                    return MacosFocusOutcome::Focused { attempts: attempt };
                }
                MacosAttemptResult::CrossSpace => return MacosFocusOutcome::CrossSpacePending,
                MacosAttemptResult::NotReady => {}
            }
        }
        MacosFocusOutcome::ExhaustedRetries { attempts: limit }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accessibility_first_enumerates_without_screen_recording() {
        let perms = MacosPermissions {
            accessibility_granted: true,
            input_monitoring_granted: true,
            screen_recording_granted: false,
        };
        assert!(perms.can_enumerate_windows_without_screen_recording());
        assert!(perms.can_capture_global_input());
        assert!(perms.missing_permissions_guidance().is_empty());

        let missing = MacosPermissions::default();
        assert!(!missing.can_enumerate_windows_without_screen_recording());
        assert_eq!(missing.missing_permissions_guidance().len(), 2);
    }

    #[test]
    fn electron_retry_policy_succeeds_within_three_attempts_and_reports_exhaustion() {
        let ok = MacosElectronRetryPolicy::run_focus_retry(MACOS_ELECTRON_MAX_ATTEMPTS, |n| {
            if n < 3 {
                MacosAttemptResult::NotReady
            } else {
                MacosAttemptResult::Raised
            }
        });
        assert_eq!(ok, MacosFocusOutcome::Focused { attempts: 3 });

        let cross = MacosElectronRetryPolicy::run_focus_retry(MACOS_ELECTRON_MAX_ATTEMPTS, |_| {
            MacosAttemptResult::CrossSpace
        });
        assert_eq!(cross, MacosFocusOutcome::CrossSpacePending);

        let exhausted =
            MacosElectronRetryPolicy::run_focus_retry(MACOS_ELECTRON_MAX_ATTEMPTS, |_| {
                MacosAttemptResult::NotReady
            });
        assert_eq!(
            exhausted,
            MacosFocusOutcome::ExhaustedRetries { attempts: 3 }
        );
    }

    #[test]
    fn secure_input_and_shortcut_defaults_prevent_system_conflicts() {
        assert_eq!(
            MacosShortcutMode::default(),
            MacosShortcutMode::OptionTabDefault
        );
        assert_eq!(
            evaluate_secure_input(true),
            SecureInputDecision::PauseForwarding
        );
        assert_eq!(
            evaluate_secure_input(false),
            SecureInputDecision::AllowCapture
        );
    }
}
