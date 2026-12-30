//! Lets the installer see that Yest KVM is open and ask it to quit, also when it runs as
//! administrator and the installer doesn't. `packaging/inno/yestkvm.iss` has the other side.

#[cfg(target_os = "windows")]
mod imp {
    use windows::Win32::Foundation::{HANDLE, HLOCAL, LocalFree, WAIT_OBJECT_0};
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows::Win32::System::Threading::{
        CreateEventW, CreateMutexW, INFINITE, WaitForSingleObject,
    };
    use windows::core::{HSTRING, PCWSTR, w};

    pub const MUTEX: &str = "yestkvm-running";
    pub const EVENT: &str = "yestkvm-quit";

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

    pub fn mark_running(name: &str) -> windows::core::Result<HANDLE> {
        let name = HSTRING::from(name);
        // SAFETY: The attributes and the name outlive the call.
        for_the_user(|sa| unsafe { CreateMutexW(Some(sa), false, PCWSTR(name.as_ptr())) })
    }

    pub fn wait_for_quit(name: &str, quit: impl FnOnce() + Send + 'static) -> Result<(), String> {
        let name = HSTRING::from(name);
        // SAFETY: The attributes and the name outlive the call.
        let event = for_the_user(|sa| unsafe {
            CreateEventW(Some(sa), false, false, PCWSTR(name.as_ptr()))
        })
        .map_err(|e| e.message())?;
        let event = event.0 as usize;
        std::thread::Builder::new()
            .name("yestkvm-quit".into())
            .spawn(move || {
                // SAFETY: The event is never closed.
                if unsafe { WaitForSingleObject(HANDLE(event as *mut _), INFINITE) }
                    == WAIT_OBJECT_0
                {
                    quit();
                }
            })
            .map(drop)
            .map_err(|e| e.to_string())
    }
}

/// Tells the installer that Yest KVM is open, until this process ends.
pub fn mark_running() {
    #[cfg(target_os = "windows")]
    if let Err(err) = imp::mark_running(imp::MUTEX) {
        tracing::warn!(%err, "the installer can't see that Yest KVM is open");
    }
}

/// Calls `quit` when the installer asks for it.
pub fn on_quit(quit: impl FnOnce() + Send + 'static) {
    #[cfg(target_os = "windows")]
    if let Err(err) = imp::wait_for_quit(imp::EVENT, quit) {
        tracing::warn!(%err, "the installer can't ask Yest KVM to quit");
    }
    #[cfg(not(target_os = "windows"))]
    drop(quit);
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;
    use windows::Win32::System::Threading::{
        EVENT_MODIFY_STATE, OpenEventW, OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE, SetEvent,
    };
    use windows::core::HSTRING;

    /// Does what the installer does, with other names than the real ones.
    #[test]
    fn the_installer_can_ask_to_quit() {
        let id = std::process::id();
        let (mutex, event) = (format!("yestkvm-test-m{id}"), format!("yestkvm-test-e{id}"));
        // SAFETY: Opens named objects that this test made.
        let sees = |name: &str| unsafe {
            OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, &HSTRING::from(name)).is_ok()
        };
        assert!(!sees(&mutex));
        imp::mark_running(&mutex).unwrap();
        assert!(sees(&mutex));

        let (tx, rx) = std::sync::mpsc::channel();
        imp::wait_for_quit(&event, move || tx.send(()).unwrap()).unwrap();
        assert!(rx.try_recv().is_err());
        // SAFETY: As above.
        unsafe {
            let handle = OpenEventW(EVENT_MODIFY_STATE, false, &HSTRING::from(&event)).unwrap();
            SetEvent(handle).unwrap();
        }
        rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn the_installer_uses_the_same_names() {
        let script = include_str!("../../../packaging/inno/yestkvm.iss");
        assert!(script.contains("#define Folder \"yestkvm\""));
        for (name, ending) in [(imp::MUTEX, "-running"), (imp::EVENT, "-quit")] {
            assert_eq!(name, format!("yestkvm{ending}"));
            assert!(script.contains(&format!("'{{#Folder}}{ending}'")));
        }
        assert_eq!(kvm_ipc::DEFAULT_IPC_ENDPOINT, r"\\.\pipe\yestkvm-daemon");
        assert!(script.contains(r"'\\.\pipe\{#Folder}-daemon'"));
    }
}
