use crate::{EmulatedInputEvent, EmulationError, InputEmulation};
use kvm_core::ModifierKey;

/// Deterministic input emulation double recording all injected events for CI tests.
#[derive(Default)]
pub struct MockInputEmulation {
    pub emitted: Vec<EmulatedInputEvent>,
    pub released_modifiers: Vec<ModifierKey>,
}

impl MockInputEmulation {
    pub fn new() -> Self {
        Self::default()
    }
}

impl InputEmulation for MockInputEmulation {
    fn emit(&mut self, event: EmulatedInputEvent) -> Result<(), EmulationError> {
        self.emitted.push(event);
        Ok(())
    }

    fn release_modifiers(&mut self, held: &[ModifierKey]) -> Result<(), EmulationError> {
        self.released_modifiers.extend_from_slice(held);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mock_emulation_records_events_and_modifier_releases() {
        let mut emu = MockInputEmulation::new();
        emu.emit(EmulatedInputEvent::MouseMoveDelta { dx: 10, dy: -5 })
            .unwrap();
        emu.release_modifiers(&[ModifierKey::LeftAlt, ModifierKey::LeftCtrl])
            .unwrap();

        assert_eq!(emu.emitted.len(), 1);
        assert_eq!(
            emu.released_modifiers,
            vec![ModifierKey::LeftAlt, ModifierKey::LeftCtrl]
        );
    }
}
