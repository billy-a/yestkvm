pub mod hub;
pub mod logic;
pub mod mock;

#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(target_os = "macos")]
pub mod macos;

use kvm_core::{Hotkey, LockFreeDeltaCoalescer};
use std::sync::Arc;
use thiserror::Error;

#[cfg(target_os = "windows")]
pub use windows::idle_for;

/// How long nobody has used this PC, or another one with its mouse and keyboard.
#[cfg(not(target_os = "windows"))]
pub fn idle_for() -> std::time::Duration {
    std::time::Duration::MAX
}

/// Events emitted by the OS input capture layer toward the KVM coordinator.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum CapturedInputEvent {
    MouseDelta {
        dx: i32,
        dy: i32,
    },
    MouseButton {
        button: u8,
        pressed: bool,
    },
    MouseWheel {
        delta_x: i32,
        delta_y: i32,
    },
    Key {
        scan_code: u32,
        virtual_key: u32,
        pressed: bool,
    },
    OverlayTrigger,
    OverlayNavigate {
        backward: bool,
    },
    OverlayQueryChar(char),
    OverlayBackspace,
    OverlayCommit,
    OverlayCancel,
    PanicReclaim,
    /// The hotkey that moves the mouse and keyboard to the other PC or back.
    SwitchPc,
    /// The hotkey that turns the cursor lock on or off.
    ToggleCursorLock,
    /// Another session has the mouse and keyboard now, see [`hub`].
    TurnLost,
}

/// Configuration for the platform input capture hook.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CaptureConfig {
    pub swallow_alt_tab: bool,
    pub override_cmd_tab_on_macos: bool,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            swallow_alt_tab: true,
            override_cmd_tab_on_macos: false,
        }
    }
}

#[derive(Debug, Error)]
pub enum CaptureError {
    #[error("input capture backend is already running")]
    AlreadyRunning,
    #[error("input capture backend error: {0}")]
    Backend(String),
}

/// OS-agnostic contract for capturing mouse/keyboard input and swallowing Alt+Tab.
pub trait InputCapture: Send {
    fn start(
        &mut self,
        config: CaptureConfig,
        coalescer: Arc<LockFreeDeltaCoalescer>,
    ) -> Result<flume::Receiver<CapturedInputEvent>, CaptureError>;

    fn set_forwarding_active(&mut self, active: bool);

    fn set_overlay_active(&mut self, _active: bool) {}

    fn set_swallow_alt_tab(&mut self, _swallow: bool) {}

    fn set_hotkeys(&mut self, _switch_pc: Option<Hotkey>, _toggle_lock: Option<Hotkey>) {}

    fn stop(&mut self) -> Result<(), CaptureError>;

    /// Set when the capture is shared with sessions to other PCs.
    fn seat(&self) -> Option<hub::Seat> {
        None
    }
}
