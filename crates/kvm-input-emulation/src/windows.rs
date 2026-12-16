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
    MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VIRTUAL_KEY, VK_APPS, VK_DELETE, VK_DIVIDE, VK_DOWN,
    VK_END, VK_HOME, VK_INSERT, VK_LCONTROL, VK_LEFT, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_NEXT,
    VK_NUMLOCK, VK_PRIOR, VK_RCONTROL, VK_RIGHT, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SNAPSHOT, VK_UP,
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

/// Normalizes a pixel offset for `MOUSEEVENTF_ABSOLUTE`. Windows maps back with
/// `floor(norm * span / 65536)`, so round up to land on the exact pixel.
fn normalize_abs(offset: i32, span: i32) -> i32 {
    let span = i64::from(span.max(1));
    let offset = i64::from(offset).clamp(0, span - 1);
    ((offset * 65536 + span - 1) / span).min(65535) as i32
}

/// Builds a normalized `0..=65535` absolute virtual-desktop mouse move event.
pub fn build_mouse_abs_input(x: i32, y: i32, vx: i32, vy: i32, vw: i32, vh: i32) -> INPUT {
    let norm_x = normalize_abs(x.saturating_sub(vx), vw);
    let norm_y = normalize_abs(y.saturating_sub(vy), vh);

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

/// Returns `true` when `vk` identifies an extended Win32 virtual key requiring `KEYEVENTF_EXTENDEDKEY`.
pub fn is_extended_vk(vk: u32) -> bool {
    matches!(
        VIRTUAL_KEY(vk as u16),
        VK_LWIN
            | VK_RWIN
            | VK_APPS
            | VK_RMENU
            | VK_RCONTROL
            | VK_INSERT
            | VK_DELETE
            | VK_HOME
            | VK_END
            | VK_PRIOR
            | VK_NEXT
            | VK_LEFT
            | VK_RIGHT
            | VK_UP
            | VK_DOWN
            | VK_DIVIDE
            | VK_NUMLOCK
            | VK_SNAPSHOT
    )
}

/// Builds a keyboard `SendInput` event using hardware scancode when present, with VK fallback
/// and explicit virtual-key + `KEYEVENTF_EXTENDEDKEY` emission for `VK_LWIN` / `VK_RWIN`.
pub fn build_key_input(scan_code: u32, virtual_key: u32, pressed: bool) -> INPUT {
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if !pressed {
        flags |= KEYEVENTF_KEYUP;
    }

    let is_win_key = virtual_key == u32::from(VK_LWIN.0) || virtual_key == u32::from(VK_RWIN.0);
    let (wvk, wscan) = if is_win_key {
        flags |= KEYEVENTF_EXTENDEDKEY;
        (VIRTUAL_KEY(virtual_key as u16), (scan_code & 0xFF) as u16)
    } else {
        if scan_code != 0 {
            flags |= KEYEVENTF_SCANCODE;
        }
        if (scan_code & 0xE000) != 0 || is_extended_vk(virtual_key) {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        (
            if scan_code == 0 {
                VIRTUAL_KEY(virtual_key as u16)
            } else {
                VIRTUAL_KEY(0)
            },
            (scan_code & 0xFF) as u16,
        )
    };

    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: wvk,
                wScan: wscan,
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
            if matches!(
                key,
                ModifierKey::RightAlt
                    | ModifierKey::RightCtrl
                    | ModifierKey::LeftMeta
                    | ModifierKey::RightMeta
            ) {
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

    #[test]
    fn build_key_input_handles_windows_key_and_extended_keys() {
        let lwin = build_key_input(0xE05B, u32::from(VK_LWIN.0), true);
        let rwin = build_key_input(0x5C, u32::from(VK_RWIN.0), false);
        let up = build_key_input(0xE048, u32::from(VK_UP.0), true);
        let del = build_key_input(0, u32::from(VK_DELETE.0), true);
        let meta_rel = build_modifier_release_inputs(&[ModifierKey::LeftMeta]);

        // SAFETY: Reading `INPUT` union fields constructed immediately above.
        unsafe {
            assert_eq!(lwin.Anonymous.ki.wVk, VK_LWIN);
            assert_eq!(lwin.Anonymous.ki.dwExtraInfo, YESTKVM_INJECT_TAG);
            assert!((lwin.Anonymous.ki.dwFlags.0 & KEYEVENTF_EXTENDEDKEY.0) != 0);
            assert_eq!(lwin.Anonymous.ki.dwFlags.0 & KEYEVENTF_SCANCODE.0, 0);

            assert_eq!(rwin.Anonymous.ki.wVk, VK_RWIN);
            assert!((rwin.Anonymous.ki.dwFlags.0 & KEYEVENTF_EXTENDEDKEY.0) != 0);
            assert!((rwin.Anonymous.ki.dwFlags.0 & KEYEVENTF_KEYUP.0) != 0);
            assert_eq!(rwin.Anonymous.ki.dwFlags.0 & KEYEVENTF_SCANCODE.0, 0);

            assert_eq!(up.Anonymous.ki.wVk, VIRTUAL_KEY(0));
            assert_eq!(up.Anonymous.ki.wScan, 0x48);
            assert!((up.Anonymous.ki.dwFlags.0 & KEYEVENTF_SCANCODE.0) != 0);
            assert!((up.Anonymous.ki.dwFlags.0 & KEYEVENTF_EXTENDEDKEY.0) != 0);

            assert_eq!(del.Anonymous.ki.wVk, VK_DELETE);
            assert!((del.Anonymous.ki.dwFlags.0 & KEYEVENTF_EXTENDEDKEY.0) != 0);
            assert_eq!(del.Anonymous.ki.dwExtraInfo, YESTKVM_INJECT_TAG);

            assert_eq!(meta_rel.len(), 1);
            assert_eq!(meta_rel[0].Anonymous.ki.wVk, VK_LWIN);
            assert!((meta_rel[0].Anonymous.ki.dwFlags.0 & KEYEVENTF_EXTENDEDKEY.0) != 0);
            assert!((meta_rel[0].Anonymous.ki.dwFlags.0 & KEYEVENTF_KEYUP.0) != 0);
        }
    }
}

#[cfg(test)]
mod abs_tests {
    use super::*;

    #[test]
    fn absolute_coordinates_round_trip_to_the_same_pixel() {
        for span in [1920, 2560, 4480, 7040] {
            for offset in 0..span {
                let norm = i64::from(normalize_abs(offset, span));
                assert_eq!(norm * i64::from(span) / 65536, i64::from(offset), "{span}");
            }
        }
    }

    /// Moves the real cursor; run on demand with `--ignored` after changing the layout.
    #[test]
    #[ignore = "moves the real cursor"]
    fn live_cursor_lands_on_the_requested_pixel() {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
        };
        use windows::Win32::UI::Input::KeyboardAndMouse::SendInput;
        use windows::Win32::UI::WindowsAndMessaging::{
            GetCursorPos, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
            SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
        };
        // SAFETY: Test-only Win32 queries and input injection.
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let (vx, vy, vw, vh) = (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            );
            println!("virtual desktop {vw}x{vh} at {vx},{vy}");
            let mut missed = Vec::new();
            for (x, y) in [
                (vx, vy),
                (vx + vw / 2 + 1, vy + 10),
                (vx + vw - 1, vy + 10),
                (vx + vw - 7, vy + vh / 3),
            ] {
                let input = build_mouse_abs_input(x, y, vx, vy, vw, vh);
                SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
                std::thread::sleep(std::time::Duration::from_millis(60));
                let mut pt = POINT::default();
                GetCursorPos(&raw mut pt).unwrap();
                println!("wanted {x},{y} got {},{}", pt.x, pt.y);
                if (pt.x, pt.y) != (x, y) {
                    missed.push((x, y, pt.x, pt.y));
                }
            }
            assert!(missed.is_empty(), "{missed:?}");
        }
    }
}
