use crate::CapturedInputEvent;
use kvm_core::ModifierKey;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

/// Magic `dwExtraInfo` tag identifying `yestkvm`-injected synthetic events so capture hooks ignore them.
pub const YESTKVM_INJECT_TAG: usize = 0x5945_5354;

pub const VK_BACK: u32 = 0x08;
pub const VK_TAB: u32 = 0x09;
pub const VK_RETURN: u32 = 0x0D;
pub const VK_SHIFT: u32 = 0x10;
pub const VK_CONTROL: u32 = 0x11;
pub const VK_MENU: u32 = 0x12;
pub const VK_ESCAPE: u32 = 0x1B;
pub const VK_SPACE: u32 = 0x20;
pub const VK_LEFT: u32 = 0x25;
pub const VK_UP: u32 = 0x26;
pub const VK_RIGHT: u32 = 0x27;
pub const VK_DOWN: u32 = 0x28;
pub const VK_LWIN: u32 = 0x5B;
pub const VK_RWIN: u32 = 0x5C;
pub const VK_SCROLL: u32 = 0x91;
pub const VK_LSHIFT: u32 = 0xA0;
pub const VK_RSHIFT: u32 = 0xA1;
pub const VK_LCONTROL: u32 = 0xA2;
pub const VK_RCONTROL: u32 = 0xA3;
pub const VK_LMENU: u32 = 0xA4;
pub const VK_RMENU: u32 = 0xA5;

const RI_MOUSE_LEFT_BUTTON_DOWN: u16 = 0x0001;
const RI_MOUSE_LEFT_BUTTON_UP: u16 = 0x0002;
const RI_MOUSE_RIGHT_BUTTON_DOWN: u16 = 0x0004;
const RI_MOUSE_RIGHT_BUTTON_UP: u16 = 0x0008;
const RI_MOUSE_MIDDLE_BUTTON_DOWN: u16 = 0x0010;
const RI_MOUSE_MIDDLE_BUTTON_UP: u16 = 0x0020;
const RI_MOUSE_BUTTON_4_DOWN: u16 = 0x0040;
const RI_MOUSE_BUTTON_4_UP: u16 = 0x0080;
const RI_MOUSE_BUTTON_5_DOWN: u16 = 0x0100;
const RI_MOUSE_BUTTON_5_UP: u16 = 0x0200;
const RI_MOUSE_WHEEL: u16 = 0x0400;
const RI_MOUSE_HWHEEL: u16 = 0x0800;

const MOD_CTRL_BIT: u8 = 0b01;
const MOD_ALT_BIT: u8 = 0b10;
const DOUBLE_TAP_WINDOW_MS: u64 = 400;

/// Lock-free detector for local panic reclaim chords (`ScrollLock x2` or `Ctrl+Alt+Backspace`).
///
/// Safe to invoke directly inside `WH_KEYBOARD_LL` without locks or heap allocations.
#[derive(Debug, Default)]
pub struct PanicChordDetector {
    held_bits: AtomicU8,
    last_scroll_ms: AtomicU64,
}

impl PanicChordDetector {
    pub const fn new() -> Self {
        Self {
            held_bits: AtomicU8::new(0),
            last_scroll_ms: AtomicU64::new(0),
        }
    }

    /// Processes a keyboard transition and returns `true` if a panic reclaim chord triggered.
    pub fn on_key(&self, vk: u32, pressed: bool, timestamp_ms: u64) -> bool {
        let mod_bit = match vk {
            VK_CONTROL | VK_LCONTROL | VK_RCONTROL => MOD_CTRL_BIT,
            VK_MENU | VK_LMENU | VK_RMENU => MOD_ALT_BIT,
            _ => 0,
        };
        if mod_bit != 0 {
            if pressed {
                self.held_bits.fetch_or(mod_bit, Ordering::Relaxed);
            } else {
                self.held_bits.fetch_and(!mod_bit, Ordering::Relaxed);
            }
            return false;
        }

        if !pressed {
            return false;
        }

        let held = self.held_bits.load(Ordering::Relaxed);
        if vk == VK_BACK && (held & (MOD_CTRL_BIT | MOD_ALT_BIT)) == (MOD_CTRL_BIT | MOD_ALT_BIT) {
            self.last_scroll_ms.store(0, Ordering::Relaxed);
            return true;
        }

        if vk == VK_SCROLL {
            let safe_now = timestamp_ms.max(1);
            let prev = self.last_scroll_ms.swap(safe_now, Ordering::Relaxed);
            if prev != 0 && safe_now.saturating_sub(prev) <= DOUBLE_TAP_WINDOW_MS {
                self.last_scroll_ms.store(0, Ordering::Relaxed);
                return true;
            }
        }

        false
    }
}

/// Decodes Win32 `RAWMOUSE` `usButtonFlags` + `usButtonData` into discrete mouse events.
pub fn decode_raw_mouse_buttons(button_flags: u16, button_data: u16) -> Vec<CapturedInputEvent> {
    let mut events = Vec::new();
    let mappings = [
        (RI_MOUSE_LEFT_BUTTON_DOWN, 1, true),
        (RI_MOUSE_LEFT_BUTTON_UP, 1, false),
        (RI_MOUSE_RIGHT_BUTTON_DOWN, 2, true),
        (RI_MOUSE_RIGHT_BUTTON_UP, 2, false),
        (RI_MOUSE_MIDDLE_BUTTON_DOWN, 3, true),
        (RI_MOUSE_MIDDLE_BUTTON_UP, 3, false),
        (RI_MOUSE_BUTTON_4_DOWN, 4, true),
        (RI_MOUSE_BUTTON_4_UP, 4, false),
        (RI_MOUSE_BUTTON_5_DOWN, 5, true),
        (RI_MOUSE_BUTTON_5_UP, 5, false),
    ];

    for (flag, button, pressed) in mappings {
        if (button_flags & flag) != 0 {
            events.push(CapturedInputEvent::MouseButton { button, pressed });
        }
    }

    if (button_flags & RI_MOUSE_WHEEL) != 0 {
        let delta_y = i32::from(button_data as i16);
        events.push(CapturedInputEvent::MouseWheel {
            delta_x: 0,
            delta_y,
        });
    }
    if (button_flags & RI_MOUSE_HWHEEL) != 0 {
        let delta_x = i32::from(button_data as i16);
        events.push(CapturedInputEvent::MouseWheel {
            delta_x,
            delta_y: 0,
        });
    }

    events
}

/// Maps a Win32 virtual-key code into a [`ModifierKey`] if applicable.
pub const fn vk_to_modifier(vk: u32) -> Option<ModifierKey> {
    match vk {
        VK_LMENU | VK_MENU => Some(ModifierKey::LeftAlt),
        VK_RMENU => Some(ModifierKey::RightAlt),
        VK_LCONTROL | VK_CONTROL => Some(ModifierKey::LeftCtrl),
        VK_RCONTROL => Some(ModifierKey::RightCtrl),
        VK_LSHIFT | VK_SHIFT => Some(ModifierKey::LeftShift),
        VK_RSHIFT => Some(ModifierKey::RightShift),
        VK_LWIN => Some(ModifierKey::LeftMeta),
        VK_RWIN => Some(ModifierKey::RightMeta),
        _ => None,
    }
}

/// Decision produced inside `WH_KEYBOARD_LL` while the Unified Alt+Tab overlay is open.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum OverlayKeyAction {
    Emit(CapturedInputEvent),
    SwallowOnly,
}

/// Classifies a key transition while the Unified Alt+Tab overlay is open.
///
/// Pure and allocation-free so it executes in nanoseconds inside `WH_KEYBOARD_LL`.
pub const fn classify_overlay_key(vk: u32, pressed: bool, shift_held: bool) -> OverlayKeyAction {
    if !pressed {
        return match vk {
            VK_MENU | VK_LMENU | VK_RMENU => {
                OverlayKeyAction::Emit(CapturedInputEvent::OverlayCommit)
            }
            _ => OverlayKeyAction::SwallowOnly,
        };
    }

    match vk {
        VK_TAB => OverlayKeyAction::Emit(CapturedInputEvent::OverlayNavigate {
            backward: shift_held,
        }),
        VK_UP | VK_LEFT => {
            OverlayKeyAction::Emit(CapturedInputEvent::OverlayNavigate { backward: true })
        }
        VK_DOWN | VK_RIGHT => {
            OverlayKeyAction::Emit(CapturedInputEvent::OverlayNavigate { backward: false })
        }
        VK_ESCAPE => OverlayKeyAction::Emit(CapturedInputEvent::OverlayCancel),
        VK_RETURN => OverlayKeyAction::Emit(CapturedInputEvent::OverlayCommit),
        VK_BACK => OverlayKeyAction::Emit(CapturedInputEvent::OverlayBackspace),
        VK_SPACE => OverlayKeyAction::Emit(CapturedInputEvent::OverlayQueryChar(' ')),
        0x30..=0x39 => {
            let ch = (vk as u8) as char;
            OverlayKeyAction::Emit(CapturedInputEvent::OverlayQueryChar(ch))
        }
        0x41..=0x5A => {
            let ch = ((vk as u8) + 32) as char;
            OverlayKeyAction::Emit(CapturedInputEvent::OverlayQueryChar(ch))
        }
        _ => OverlayKeyAction::SwallowOnly,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panic_chord_detects_scroll_lock_double_tap_and_ctrl_alt_backspace() {
        let detector = PanicChordDetector::new();
        assert!(!detector.on_key(VK_SCROLL, true, 1000));
        assert!(!detector.on_key(VK_SCROLL, true, 1600));
        assert!(detector.on_key(VK_SCROLL, true, 1850));

        assert!(!detector.on_key(VK_LCONTROL, true, 2000));
        assert!(!detector.on_key(VK_LMENU, true, 2010));
        assert!(detector.on_key(VK_BACK, true, 2020));
    }

    #[test]
    fn raw_mouse_decoder_handles_buttons_and_signed_wheels() {
        let wheel_down = (-120i16) as u16;
        let events =
            decode_raw_mouse_buttons(RI_MOUSE_LEFT_BUTTON_DOWN | RI_MOUSE_WHEEL, wheel_down);
        assert_eq!(
            events,
            vec![
                CapturedInputEvent::MouseButton {
                    button: 1,
                    pressed: true
                },
                CapturedInputEvent::MouseWheel {
                    delta_x: 0,
                    delta_y: -120
                },
            ]
        );
    }

    #[test]
    fn vk_to_modifier_maps_expected_keys() {
        assert_eq!(vk_to_modifier(VK_LMENU), Some(ModifierKey::LeftAlt));
        assert_eq!(vk_to_modifier(VK_RCONTROL), Some(ModifierKey::RightCtrl));
        assert_eq!(vk_to_modifier(VK_TAB), None);
    }

    #[test]
    fn overlay_key_classifier_maps_navigation_search_commit_and_cancel() {
        assert_eq!(
            classify_overlay_key(VK_TAB, true, false),
            OverlayKeyAction::Emit(CapturedInputEvent::OverlayNavigate { backward: false })
        );
        assert_eq!(
            classify_overlay_key(VK_TAB, true, true),
            OverlayKeyAction::Emit(CapturedInputEvent::OverlayNavigate { backward: true })
        );
        assert_eq!(
            classify_overlay_key(0x52, true, false), // 'R' -> 'r'
            OverlayKeyAction::Emit(CapturedInputEvent::OverlayQueryChar('r'))
        );
        assert_eq!(
            classify_overlay_key(VK_BACK, true, false),
            OverlayKeyAction::Emit(CapturedInputEvent::OverlayBackspace)
        );
        assert_eq!(
            classify_overlay_key(VK_ESCAPE, true, false),
            OverlayKeyAction::Emit(CapturedInputEvent::OverlayCancel)
        );
        assert_eq!(
            classify_overlay_key(VK_LMENU, false, false),
            OverlayKeyAction::Emit(CapturedInputEvent::OverlayCommit)
        );
    }
}
