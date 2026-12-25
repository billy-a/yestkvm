//! Reads the gamepads of this PC and shows the ones of another PC to games here.
//!
//! Reading uses XInput, so it covers Xbox controllers and those that act like one. Showing one
//! needs the ViGEmBus driver, which the user installs.

mod reader;
#[cfg(target_os = "windows")]
mod windows;

pub use kvm_core::PadState;
#[cfg(target_os = "windows")]
pub use windows::{PadReader, VirtualPads, driver_ready, plugged_in};

/// Most gamepads XInput can have at once.
pub const MAX_PADS: usize = 4;

/// `None` means the gamepad was unplugged.
pub type PadChange = (u8, Option<PadState>);

#[cfg(not(target_os = "windows"))]
pub struct PadReader;

#[cfg(not(target_os = "windows"))]
impl PadReader {
    pub fn start(_on_change: impl FnMut(PadChange) + Send + 'static) -> Self {
        Self
    }

    pub fn set_active(&self, _active: bool) {}
}

#[cfg(not(target_os = "windows"))]
pub fn driver_ready() -> bool {
    false
}

#[cfg(not(target_os = "windows"))]
pub fn plugged_in() -> u8 {
    0
}

#[cfg(not(target_os = "windows"))]
pub struct VirtualPads;

#[cfg(not(target_os = "windows"))]
impl VirtualPads {
    pub fn start(on_error: impl FnOnce(String) + Send + 'static) -> Self {
        on_error("not available on this system".into());
        Self
    }

    pub fn apply(&self, _change: PadChange) -> bool {
        false
    }
}
