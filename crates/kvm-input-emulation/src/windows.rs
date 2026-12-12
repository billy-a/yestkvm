//! Windows input emulation backend (`SendInput`, Phase 1A).
//!
//! Tags injected events via `dwExtraInfo` so local capture hooks ignore synthetic input.

use crate::{EmulatedInputEvent, EmulationError, InputEmulation};
use kvm_core::ModifierKey;
use windows::Win32::UI::Input::KeyboardAndMouse::{INPUT_KEYBOARD, INPUT_TYPE};

/// Magic `dwExtraInfo` tag identifying `yestkvm`-injected `SendInput` events.
pub const YESTKVM_INJECT_TAG: usize = 0x5945_5354;

#[derive(Default)]
pub struct WindowsInputEmulation;

impl WindowsInputEmulation {
    pub fn new() -> Self {
        Self
    }

    pub const fn keyboard_input_type() -> INPUT_TYPE {
        INPUT_KEYBOARD
    }
}

impl InputEmulation for WindowsInputEmulation {
    fn emit(&mut self, _event: EmulatedInputEvent) -> Result<(), EmulationError> {
        Err(EmulationError::Backend(
            "Windows SendInput emulation lands in Phase 1A".into(),
        ))
    }

    fn release_modifiers(&mut self, _held: &[ModifierKey]) -> Result<(), EmulationError> {
        Err(EmulationError::Backend(
            "Windows modifier release lands in Phase 1A".into(),
        ))
    }
}
