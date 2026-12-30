//! Makes sure Yest KVM is open only once, and lets others ask the open one for something: a second
//! start wants its window, the installer wants it to quit. This also works when only one of the two
//! runs as administrator. `packaging/inno/yestkvm.iss` has the installer's side.

#[cfg(target_os = "windows")]
mod imp {
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HLOCAL,
        LocalFree, WAIT_OBJECT_0,
    };
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows::Win32::System::Threading::{
        CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, INFINITE, OpenEventW, OpenMutexW,
        SYNCHRONIZATION_SYNCHRONIZE, SetEvent, WaitForSingleObject,
    };
    use windows::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};
    use windows::core::{HSTRING, w};

    pub const MUTEX: &str = "yestkvm-running";
    pub const QUIT: &str = "yestkvm-quit";
    pub const SHOW: &str = "yestkvm-show";
    pub const CLOSING: &str = "yestkvm-closing";

    /// Calls `create` with permissions that let the signed-in user wait for the object and set it,
    /// whatever rights this process has.
    fn for_the_user<T>(
        create: impl FnOnce(*const SECURITY_ATTRIBUTES) -> windows::core::Result<T>,
    ) -> windows::core::Result<T> {
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: The descriptor is freed after its only use.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                w!("D:(A;;GA;;;OW)(A;;GA;;;SY)(A;;0x00100002;;;IU)S:(ML;;NW;;;ME)"),
                SDDL_REVISION_1,
                &raw mut descriptor,
                None,
            )?;
            let attributes = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor.0,
                bInheritHandle: false.into(),
            };
            let created = create(&raw const attributes);
            LocalFree(Some(HLOCAL(descriptor.0)));
            created
        }
    }

    /// Whether this process is the first one with `mutex`. It stays the first until it ends.
    pub fn claim(mutex: &str) -> windows::core::Result<bool> {
        let name = HSTRING::from(mutex);
        // SAFETY: The attributes and the name outlive the call. The first one never closes it.
        let first = for_the_user(|sa| unsafe {
            let handle = CreateMutexW(Some(sa), false, &name)?;
            let first = GetLastError() != ERROR_ALREADY_EXISTS;
            if !first {
                CloseHandle(handle)?;
            }
            Ok(first)
        });
        match first {
            // Made by a copy with more rights.
            Err(err) if err.code() == ERROR_ACCESS_DENIED.to_hresult() => Ok(false),
            first => first,
        }
    }

    /// Whether some process claimed `mutex`.
    pub fn is_claimed(mutex: &str) -> bool {
        // SAFETY: Opens the object and closes it again.
        unsafe {
            OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, &HSTRING::from(mutex))
                .and_then(|handle| CloseHandle(handle))
                .is_ok()
        }
    }

    /// An event that others can set with [`ask`]. Asking before someone waits for it is fine.
    pub struct Asked(HANDLE);

    // SAFETY: Any thread can wait for an event.
    unsafe impl Send for Asked {}

    impl Asked {
        pub fn new(name: &str) -> windows::core::Result<Self> {
            let name = HSTRING::from(name);
            // SAFETY: The attributes and the name outlive the call.
            for_the_user(|sa| unsafe { CreateEventW(Some(sa), false, false, &name) }).map(Self)
        }

        /// Until someone asks. The event is never closed.
        pub fn wait(&self) -> bool {
            // SAFETY: Waits for a live handle.
            unsafe { WaitForSingleObject(self.0, INFINITE) == WAIT_OBJECT_0 }
        }
    }

    pub fn ask(name: &str) -> windows::core::Result<()> {
        // SAFETY: Sets an event that the open copy made. Its handle goes away with this process.
        unsafe {
            // The open copy may only come to the front if this one, which the user just started,
            // allows it.
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            SetEvent(OpenEventW(EVENT_MODIFY_STATE, false, &HSTRING::from(name))?)
        }
    }
}

#[cfg(target_os = "windows")]
use std::time::{Duration, Instant};

#[cfg(target_os = "windows")]
pub struct Running {
    quit: Option<imp::Asked>,
    show: Option<imp::Asked>,
}

#[cfg(target_os = "windows")]
impl Running {
    /// `None` if Yest KVM is already open. Waits for one that is just closing.
    pub fn claim() -> Option<Self> {
        let give_up = Instant::now() + Duration::from_secs(20);
        loop {
            match imp::claim(imp::MUTEX) {
                Ok(true) => break,
                Ok(false) if imp::is_claimed(imp::CLOSING) && Instant::now() < give_up => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Ok(false) => return None,
                Err(err) => {
                    tracing::warn!(%err, "others can't see that Yest KVM is open");
                    break;
                }
            }
        }
        let asked = |name| {
            imp::Asked::new(name)
                .inspect_err(|err| tracing::warn!(%err, name, "others can't ask this"))
                .ok()
        };
        Some(Self {
            quit: asked(imp::QUIT),
            show: asked(imp::SHOW),
        })
    }

    /// Asks the open copy to show its window.
    pub fn show_other() {
        if let Err(err) = imp::ask(imp::SHOW) {
            tracing::warn!(%err, "could not show the window of the open Yest KVM");
        }
    }

    /// From now on this copy can't show its window anymore.
    pub fn closing() {
        let _ = imp::claim(imp::CLOSING);
    }

    /// Calls `show` for a second start and `quit` for the installer, each on a thread of its own.
    pub fn listen(self, show: impl Fn() + Send + 'static, quit: impl Fn() + Send + 'static) {
        fn on(asked: Option<imp::Asked>, name: &str, then: impl Fn() + Send + 'static) {
            let Some(asked) = asked else { return };
            let spawned = std::thread::Builder::new()
                .name(name.into())
                .spawn(move || {
                    while asked.wait() {
                        then();
                    }
                });
            if let Err(err) = spawned {
                tracing::warn!(%err, name, "could not start a thread");
            }
        }
        on(self.show, imp::SHOW, show);
        on(self.quit, imp::QUIT, quit);
    }
}

#[cfg(not(target_os = "windows"))]
pub struct Running;

#[cfg(not(target_os = "windows"))]
impl Running {
    pub fn claim() -> Option<Self> {
        Some(Self)
    }

    pub fn show_other() {}

    pub fn closing() {}

    pub fn listen(self, _show: impl Fn() + Send + 'static, _quit: impl Fn() + Send + 'static) {}
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;

    /// Does what the installer and a second start do, with other names than the real ones.
    #[test]
    fn others_can_ask_the_open_copy() {
        let id = std::process::id();
        let (mutex, show) = (format!("yestkvm-test-m{id}"), format!("yestkvm-test-s{id}"));
        assert!(!imp::is_claimed(&mutex));
        assert!(imp::claim(&mutex).unwrap());
        assert!(imp::is_claimed(&mutex));
        assert!(!imp::claim(&mutex).unwrap(), "a second copy");

        assert!(imp::ask(&show).is_err(), "nobody there");
        let asked = imp::Asked::new(&show).unwrap();
        // The window is not there yet.
        imp::ask(&show).unwrap();
        let running = Running {
            quit: None,
            show: Some(asked),
        };
        let (tx, rx) = std::sync::mpsc::channel();
        running.listen(move || tx.send(()).unwrap(), || {});
        for _ in 0..2 {
            rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
            imp::ask(&show).unwrap();
        }
    }

    #[test]
    fn the_installer_uses_the_same_names() {
        let script = include_str!("../../../packaging/inno/yestkvm.iss");
        assert!(script.contains("#define Folder \"yestkvm\""));
        for (name, ending) in [(imp::MUTEX, "-running"), (imp::QUIT, "-quit")] {
            assert_eq!(name, format!("yestkvm{ending}"));
            assert!(script.contains(&format!("'{{#Folder}}{ending}'")));
        }
        assert_eq!(kvm_ipc::DEFAULT_IPC_ENDPOINT, r"\\.\pipe\yestkvm-daemon");
        assert!(script.contains(r"'\\.\pipe\{#Folder}-daemon'"));
    }
}
