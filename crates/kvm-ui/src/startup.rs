//! "Start with Windows": an entry in the list of programs that Windows opens after sign-in. The
//! same list is in Task Manager and in Windows Settings, where it can be switched off as well.

#[cfg(target_os = "windows")]
mod imp {
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, WIN32_ERROR};
    use windows::Win32::System::Registry::{
        HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ, RegDeleteKeyValueW,
        RegGetValueW, RegSetKeyValueW,
    };
    use windows::core::{HSTRING, Result};

    /// The value of [`List`] and of the uninstaller.
    pub const NAME: &str = "Yest KVM";

    pub struct List {
        pub run: String,
        /// Where Windows remembers which programs were switched off.
        pub approved: String,
    }

    impl Default for List {
        fn default() -> Self {
            let windows = r"Software\Microsoft\Windows\CurrentVersion";
            Self {
                run: format!(r"{windows}\Run"),
                approved: format!(r"{windows}\Explorer\StartupApproved\Run"),
            }
        }
    }

    fn unless_missing(result: WIN32_ERROR) -> Result<()> {
        if result == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        result.ok()
    }

    impl List {
        pub fn command(&self) -> Option<String> {
            let mut text = [0u16; 1024];
            let mut bytes = std::mem::size_of_val(&text) as u32;
            // SAFETY: Windows writes at most `bytes` into `text` and ends it with a zero.
            unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    &HSTRING::from(&self.run),
                    &HSTRING::from(NAME),
                    RRF_RT_REG_SZ,
                    None,
                    Some(text.as_mut_ptr().cast()),
                    Some(&raw mut bytes),
                )
            }
            .ok()
            .ok()?;
            let end = text.iter().position(|c| *c == 0)?;
            Some(String::from_utf16_lossy(&text[..end]))
        }

        fn switched_off(&self) -> bool {
            let mut state = [0u8; 64];
            let mut bytes = state.len() as u32;
            // SAFETY: Windows writes at most `bytes` into `state`.
            let read = unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    &HSTRING::from(&self.approved),
                    &HSTRING::from(NAME),
                    RRF_RT_REG_BINARY,
                    None,
                    Some(state.as_mut_ptr().cast()),
                    Some(&raw mut bytes),
                )
            };
            // An odd first byte means off, for example 3 after Task Manager.
            read.is_ok() && state[0] & 1 == 1
        }

        /// Whether Windows opens Yest KVM with exactly this command.
        pub fn has(&self, command: &str) -> bool {
            self.command()
                .is_some_and(|c| c.eq_ignore_ascii_case(command))
                && !self.switched_off()
        }

        pub fn add(&self, command: &str) -> Result<()> {
            let text: Vec<u16> = command.encode_utf16().chain([0]).collect();
            // SAFETY: `text` ends with a zero and outlives the call.
            unsafe {
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    &HSTRING::from(&self.run),
                    &HSTRING::from(NAME),
                    REG_SZ.0,
                    Some(text.as_ptr().cast()),
                    std::mem::size_of_val(text.as_slice()) as u32,
                )
            }
            .ok()?;
            self.forget_switch()
        }

        pub fn remove(&self) -> Result<()> {
            // SAFETY: Deletes the entry of this program.
            unless_missing(unsafe {
                RegDeleteKeyValueW(
                    HKEY_CURRENT_USER,
                    &HSTRING::from(&self.run),
                    &HSTRING::from(NAME),
                )
            })?;
            self.forget_switch()
        }

        fn forget_switch(&self) -> Result<()> {
            // SAFETY: As in `remove`.
            unless_missing(unsafe {
                RegDeleteKeyValueW(
                    HKEY_CURRENT_USER,
                    &HSTRING::from(&self.approved),
                    &HSTRING::from(NAME),
                )
            })
        }
    }

    pub fn own_command() -> Option<String> {
        let exe = std::env::current_exe().ok()?;
        Some(format!("\"{}\" --tray", exe.to_str()?))
    }
}

pub fn is_on() -> bool {
    #[cfg(target_os = "windows")]
    return imp::own_command().is_some_and(|command| imp::List::default().has(&command));
    #[cfg(not(target_os = "windows"))]
    false
}

pub fn set(on: bool) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        let list = imp::List::default();
        if on {
            let command = imp::own_command().ok_or("cannot find own executable")?;
            list.add(&command)
        } else {
            list.remove()
        }
        .map_err(|e| e.message())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = on;
        Err("only on Windows".into())
    }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::imp::{List, NAME, own_command};
    use windows::Win32::System::Registry::{
        HKEY_CURRENT_USER, REG_BINARY, RegDeleteTreeW, RegSetKeyValueW,
    };
    use windows::core::HSTRING;

    /// Uses keys of its own instead of the list of this PC.
    #[test]
    fn the_entry_can_be_turned_on_and_off() {
        let key = format!(r"Software\yestkvm-test-{}", std::process::id());
        let list = List {
            run: format!(r"{key}\Run"),
            approved: format!(r"{key}\Approved"),
        };
        let command = own_command().unwrap();
        let task_manager = |first: u8| {
            let state = [first, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8];
            // SAFETY: Writes the state that Task Manager writes, into the test's own key.
            unsafe {
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    &HSTRING::from(&list.approved),
                    &HSTRING::from(NAME),
                    REG_BINARY.0,
                    Some(state.as_ptr().cast()),
                    state.len() as u32,
                )
            }
            .ok()
            .unwrap();
        };
        assert!(!list.has(&command));
        list.remove().unwrap();

        list.add(&command).unwrap();
        assert_eq!(list.command().as_ref(), Some(&command));
        assert!(command.starts_with('"') && command.ends_with(".exe\" --tray"));
        assert!(list.has(&command));
        assert!(!list.has(r#""C:\another\yestkvm.exe" --tray"#));

        task_manager(3);
        assert!(!list.has(&command), "switched off in Task Manager");
        task_manager(2);
        assert!(list.has(&command));
        task_manager(3);
        list.add(&command).unwrap();
        assert!(list.has(&command), "turned on again here");

        list.remove().unwrap();
        let left = list.command();
        // SAFETY: Deletes the test's own key.
        unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(&key)) }
            .ok()
            .unwrap();
        assert_eq!(left, None);
    }

    #[test]
    fn the_uninstaller_removes_the_same_entry() {
        let script = include_str!("../../../packaging/inno/yestkvm.iss");
        let list = List::default();
        for text in [NAME, &list.run, &list.approved] {
            assert!(script.contains(&format!("'{text}'")), "{text}");
        }
    }
}
