pub mod mock;
pub mod queued;

#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(target_os = "macos")]
pub mod macos;

use kvm_core::ModifierKey;
use thiserror::Error;

/// Events injected into the local OS when acting as a controlled target peer.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum EmulatedInputEvent {
    MouseMoveDelta {
        dx: i32,
        dy: i32,
    },
    MouseMoveAbs {
        x: i32,
        y: i32,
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
}

#[derive(Debug, Error)]
pub enum EmulationError {
    #[error("input emulation error: {0}")]
    Backend(String),
}

/// OS-agnostic contract for synthesizing mouse/keyboard input and releasing stuck modifiers.
pub trait InputEmulation: Send {
    fn emit(&mut self, event: EmulatedInputEvent) -> Result<(), EmulationError>;

    /// Releases every modifier key in `held` to guarantee zero stuck keys on focus leave/disconnect.
    fn release_modifiers(&mut self, held: &[ModifierKey]) -> Result<(), EmulationError>;

    /// Whether something the mouse was told to do is still on its way. The cursor is not where it
    /// belongs until then.
    fn mouse_pending(&self) -> bool {
        false
    }

    /// Does `work`, such as bringing a window to the front, before any input that comes after it.
    fn before_next(&mut self, work: Box<dyn FnOnce() + Send>) {
        work();
    }
}
