//! Windows input emulation backend (`SendInput`, Phase 1A).
//!
//! Tags all injected events via `dwExtraInfo = YESTKVM_INJECT_TAG` so local capture hooks
//! ignore synthetic input and prevent echo loops.

use crate::{EmulatedInputEvent, EmulationError, InputEmulation};
use kvm_core::ModifierKey;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, INPUT_TYPE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSE_EVENT_FLAGS,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
    MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VIRTUAL_KEY, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN,
    VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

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

/// Builds a relative `SendInput` mouse delta event.
pub fn build_mouse_delta_input(dx: i32, dy: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE,
                time: 0,
                dwExtraInfo: YESTKVM_INJECT_TAG,
            },
        },
    }
}

/// Builds a normalized `0..=65535` absolute virtual-desktop mouse move event.
pub fn build_mouse_abs_input(x: i32, y: i32, vx: i32, vy: i32, vw: i32, vh: i32) -> INPUT {
    let safe_w = vw.max(1) as f64;
    let safe_h = vh.max(1) as f64;
    let norm_x = ((((x - vx) as f64) / safe_w) * 65535.0)
        .round()
        .clamp(0.0, 65535.0) as i32;
    let norm_y = ((((y - vy) as f64) / safe_h) * 65535.0)
        .round()
        .clamp(0.0, 65535.0) as i32;

    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: norm_x,
                dy: norm_y,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                time: 0,
                dwExtraInfo: YESTKVM_INJECT_TAG,
            },
        },
    }
}

/// Builds a mouse button up/down `SendInput` event (`1=L, 2=R, 3=M, 4=X1, 5=X2`).
pub fn build_mouse_button_input(button: u8, pressed: bool) -> Option<INPUT> {
    let (flags, mouse_data): (MOUSE_EVENT_FLAGS, u32) = match (button, pressed) {
        (1, true) => (MOUSEEVENTF_LEFTDOWN, 0),
        (1, false) => (MOUSEEVENTF_LEFTUP, 0),
        (2, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
        (2, false) => (MOUSEEVENTF_RIGHTUP, 0),
        (3, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
        (3, false) => (MOUSEEVENTF_MIDDLEUP, 0),
        (4, true) => (MOUSEEVENTF_XDOWN, 1),
        (4, false) => (MOUSEEVENTF_XUP, 1),
        (5, true) => (MOUSEEVENTF_XDOWN, 2),
        (5, false) => (MOUSEEVENTF_XUP, 2),
        _ => return None,
    };

    Some(INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: mouse_data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: YESTKVM_INJECT_TAG,
            },
        },
    })
}

/// Builds vertical and/or horizontal mouse wheel `SendInput` events.
pub fn build_mouse_wheel_inputs(delta_x: i32, delta_y: i32) -> Vec<INPUT> {
    let mut out = Vec::new();
    if delta_y != 0 {
        out.push(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: delta_y as u32,
                    dwFlags: MOUSEEVENTF_WHEEL,
                    time: 0,
                    dwExtraInfo: YESTKVM_INJECT_TAG,
                },
            },
        });
    }
    if delta_x != 0 {
        out.push(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: delta_x as u32,
                    dwFlags: MOUSEEVENTF_HWHEEL,
                    time: 0,
                    dwExtraInfo: YESTKVM_INJECT_TAG,
                },
            },
        });
    }
    out
}

/// Builds a keyboard `SendInput` event using hardware scancode when present, with VK fallback.
pub fn build_key_input(scan_code: u32, virtual_key: u32, pressed: bool) -> INPUT {
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if !pressed {
        flags |= KEYEVENTF_KEYUP;
    }
    if scan_code != 0 {
        flags |= KEYEVENTF_SCANCODE;
    }
    if (scan_code & 0xE000) != 0 {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }

    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: if scan_code == 0 {
                    VIRTUAL_KEY(virtual_key as u16)
                } else {
                    VIRTUAL_KEY(0)
                },
                wScan: (scan_code & 0xFF) as u16,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: YESTKVM_INJECT_TAG,
            },
        },
    }
}

/// Builds batched key-up `INPUT` events for all currently held [`ModifierKey`]s.
pub fn build_modifier_release_inputs(held: &[ModifierKey]) -> Vec<INPUT> {
    held.iter()
        .map(|key| {
            let vk = match key {
                ModifierKey::LeftAlt => VK_LMENU,
                ModifierKey::RightAlt => VK_RMENU,
                ModifierKey::LeftCtrl => VK_LCONTROL,
                ModifierKey::RightCtrl => VK_RCONTROL,
                ModifierKey::LeftShift => VK_LSHIFT,
                ModifierKey::RightShift => VK_RSHIFT,
                ModifierKey::LeftMeta => VK_LWIN,
                ModifierKey::RightMeta => VK_RWIN,
            };
            let mut flags = KEYEVENTF_KEYUP;
            if matches!(key, ModifierKey::RightAlt | ModifierKey::RightCtrl) {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: vk,
                        wScan: 0,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: YESTKVM_INJECT_TAG,
                    },
                },
            }
        })
        .collect()
}

fn dispatch_inputs(inputs: &[INPUT]) -> Result<(), EmulationError> {
    if inputs.is_empty() {
        return Ok(());
    }
    // SAFETY: `inputs` is a contiguous initialized slice of Win32 `INPUT` structures.
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent != inputs.len() as u32 {
        return Err(EmulationError::Backend(format!(
            "SendInput injected {sent}/{} events (blocked by UIPI or desktop state)",
            inputs.len()
        )));
    }
    Ok(())
}

impl InputEmulation for WindowsInputEmulation {
    fn emit(&mut self, event: EmulatedInputEvent) -> Result<(), EmulationError> {
        match event {
            EmulatedInputEvent::MouseMoveDelta { dx, dy } => {
                dispatch_inputs(&[build_mouse_delta_input(dx, dy)])
            }
            EmulatedInputEvent::MouseMoveAbs { x, y } => {
                // SAFETY: Virtual desktop bounding metrics are read-only OS queries.
                let (vx, vy, vw, vh) = unsafe {
                    (
                        GetSystemMetrics(SM_XVIRTUALSCREEN),
                        GetSystemMetrics(SM_YVIRTUALSCREEN),
                        GetSystemMetrics(SM_CXVIRTUALSCREEN),
                        GetSystemMetrics(SM_CYVIRTUALSCREEN),
                    )
                };
                dispatch_inputs(&[build_mouse_abs_input(x, y, vx, vy, vw, vh)])
            }
            EmulatedInputEvent::MouseButton { button, pressed } => {
                if let Some(input) = build_mouse_button_input(button, pressed) {
                    dispatch_inputs(&[input])
                } else {
                    Ok(())
                }
            }
            EmulatedInputEvent::MouseWheel { delta_x, delta_y } => {
                let inputs = build_mouse_wheel_inputs(delta_x, delta_y);
                dispatch_inputs(&inputs)
            }
            EmulatedInputEvent::Key {
                scan_code,
                virtual_key,
                pressed,
            } => dispatch_inputs(&[build_key_input(scan_code, virtual_key, pressed)]),
        }
    }

    fn release_modifiers(&mut self, held: &[ModifierKey]) -> Result<(), EmulationError> {
        let inputs = build_modifier_release_inputs(held);
        dispatch_inputs(&inputs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builders_tag_all_inputs_and_scale_virtual_screen() {
        let delta = build_mouse_delta_input(15, -8);
        // SAFETY: Reading `INPUT` union field constructed on line above.
        unsafe {
            assert_eq!(delta.Anonymous.mi.dx, 15);
            assert_eq!(delta.Anonymous.mi.dy, -8);
            assert_eq!(delta.Anonymous.mi.dwExtraInfo, YESTKVM_INJECT_TAG);
        }

        let abs = build_mouse_abs_input(0, 0, -1920, 0, 3840, 1080);
        // SAFETY: Reading `INPUT` union field constructed on line above.
        unsafe {
            assert!((abs.Anonymous.mi.dx - 32768).abs() <= 1);
            assert_eq!(abs.Anonymous.mi.dy, 0);
            assert_eq!(abs.Anonymous.mi.dwExtraInfo, YESTKVM_INJECT_TAG);
        }

        let rels = build_modifier_release_inputs(&[ModifierKey::LeftAlt, ModifierKey::RightCtrl]);
        assert_eq!(rels.len(), 2);
        // SAFETY: Reading `INPUT` union field constructed on line above.
        unsafe {
            assert_eq!(rels[0].Anonymous.ki.wVk, VK_LMENU);
            assert_eq!(rels[1].Anonymous.ki.wVk, VK_RCONTROL);
            assert!((rels[1].Anonymous.ki.dwFlags.0 & KEYEVENTF_KEYUP.0) != 0);
            assert!((rels[1].Anonymous.ki.dwFlags.0 & KEYEVENTF_EXTENDEDKEY.0) != 0);
        }
    }
}
