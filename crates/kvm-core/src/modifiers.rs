use serde::{Deserialize, Serialize};

/// Keyboard modifier keys tracked to guarantee clean release across peer switches.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum ModifierKey {
    LeftAlt = 0,
    RightAlt = 1,
    LeftCtrl = 2,
    RightCtrl = 3,
    LeftShift = 4,
    RightShift = 5,
    LeftMeta = 6,
    RightMeta = 7,
}

impl ModifierKey {
    pub const ALL: [Self; 8] = [
        Self::LeftAlt,
        Self::RightAlt,
        Self::LeftCtrl,
        Self::RightCtrl,
        Self::LeftShift,
        Self::RightShift,
        Self::LeftMeta,
        Self::RightMeta,
    ];

    const fn mask(self) -> u8 {
        1u8 << (self as u8)
    }
}

/// Bitmask tracker of currently depressed modifier keys to prevent stuck keys.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ModifierState(u8);

impl ModifierState {
    pub const fn new() -> Self {
        Self(0)
    }

    pub fn set_pressed(&mut self, key: ModifierKey, pressed: bool) {
        if pressed {
            self.0 |= key.mask();
        } else {
            self.0 &= !key.mask();
        }
    }

    pub const fn is_pressed(self, key: ModifierKey) -> bool {
        (self.0 & key.mask()) != 0
    }

    pub const fn any_pressed(self) -> bool {
        self.0 != 0
    }

    pub const fn is_alt_held(self) -> bool {
        self.is_pressed(ModifierKey::LeftAlt) || self.is_pressed(ModifierKey::RightAlt)
    }

    /// Returns all currently held modifier keys and clears the state to zero.
    pub fn drain_all_held(&mut self) -> Vec<ModifierKey> {
        let held = ModifierKey::ALL
            .into_iter()
            .filter(|&k| self.is_pressed(k))
            .collect();
        self.0 = 0;
        held
    }
}
