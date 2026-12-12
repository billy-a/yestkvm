//! macOS input emulation backend stub (`CGEventPost`, Phase 2).

use crate::{EmulatedInputEvent, EmulationError, InputEmulation};
use kvm_core::ModifierKey;

#[derive(Default)]
pub struct MacosInputEmulation;

impl InputEmulation for MacosInputEmulation {
    fn emit(&mut self, _event: EmulatedInputEvent) -> Result<(), EmulationError> {
        Err(EmulationError::Backend(
            "macOS CGEventPost emulation lands in Phase 2".into(),
        ))
    }

    fn release_modifiers(&mut self, _held: &[ModifierKey]) -> Result<(), EmulationError> {
        Err(EmulationError::Backend(
            "macOS modifier release lands in Phase 2".into(),
        ))
    }
}
