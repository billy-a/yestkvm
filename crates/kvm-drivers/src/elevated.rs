//! Work that needs administrator rights runs in a second copy of this program. Only its exit code
//! comes back.

use std::path::{Path, PathBuf};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_CANCELLED, ERROR_SUCCESS, ERROR_SUCCESS_REBOOT_REQUIRED, HANDLE, WIN32_ERROR,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
use windows::Win32::UI::Shell::{
    FOLDERID_ProgramFiles, FOLDERID_System, FOLDERID_Windows, KF_FLAG_DEFAULT,
    SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, SHGetKnownFolderPath, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
use windows::core::{GUID, PCWSTR, Result, w};

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Runs this executable as administrator with `args` and waits for its exit code.
pub fn run(args: &str) -> std::result::Result<u32, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot locate own executable: {e}"))?;
    let exe_w = wide(&exe.to_string_lossy());
    let args_w = wide(args);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(exe_w.as_ptr()),
        lpParameters: PCWSTR(args_w.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    // SAFETY: All strings outlive the call; the process handle is closed by `wait`.
    unsafe {
        ShellExecuteExW(&raw mut info).map_err(|e| {
            if e.code() == ERROR_CANCELLED.to_hresult() {
                "The administrator prompt was cancelled.".to_string()
            } else {
                format!("Could not start the elevated installer: {e}")
            }
        })?;
        wait(info.hProcess).map_err(|e| format!("installer exit code: {e}"))
    }
}

/// # Safety
/// `process` must be an open process handle. It is closed here.
unsafe fn wait(process: HANDLE) -> Result<u32> {
    let mut code = 1u32;
    // SAFETY: Promised by the caller.
    unsafe {
        let _ = WaitForSingleObject(process, INFINITE);
        let got = GetExitCodeProcess(process, &raw mut code);
        let _ = CloseHandle(process);
        got.map(|()| code)
    }
}

/// Whether Windows has to restart, as the exit code of the elevated copy.
pub fn exit_code(result: Result<bool>) -> i32 {
    match result {
        Ok(false) => 0,
        Ok(true) => ERROR_SUCCESS_REBOOT_REQUIRED.0 as i32,
        Err(e) => e.code().0,
    }
}

/// Whether an exit code, also one of Windows Installer, asks for a restart.
pub fn restart_needed(code: u32) -> Result<bool> {
    const RESTART_STARTED: u32 = 1641;
    match WIN32_ERROR(code) {
        ERROR_SUCCESS => Ok(false),
        ERROR_SUCCESS_REBOOT_REQUIRED | WIN32_ERROR(RESTART_STARTED) => Ok(true),
        error => Err(error.to_hresult().into()),
    }
}

/// The other way round of [`exit_code`], with a text for the user.
pub fn read_exit_code(code: u32) -> std::result::Result<bool, String> {
    restart_needed(code).map_err(|e| format!("{} (code {:#x})", e.message().trim(), e.code().0))
}

/// Asked from Windows, because a normal program can change the environment variables that an
/// elevated one gets.
fn known_folder(id: &GUID) -> Result<PathBuf> {
    // SAFETY: The string is copied before it is freed.
    unsafe {
        let raw = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None)?;
        let path = raw.to_string();
        CoTaskMemFree(Some(raw.0.cast()));
        Ok(path?.into())
    }
}

pub fn system_folder() -> Result<PathBuf> {
    known_folder(&FOLDERID_System)
}

pub fn windows_folder() -> Result<PathBuf> {
    known_folder(&FOLDERID_Windows)
}

/// A new folder where only administrators can write, so nothing can be swapped between the check
/// of a file and its use. Deleted with everything in it on drop.
pub struct SafeFolder(PathBuf);

impl SafeFolder {
    pub fn new() -> Result<Self> {
        Self::in_folder(&known_folder(&FOLDERID_ProgramFiles)?)
    }

    fn in_folder(parent: &Path) -> Result<Self> {
        let path = parent.join(format!("Yest KVM driver setup {}", std::process::id()));
        // Fails when it exists, because then it is not ours.
        std::fs::create_dir(&path)?;
        Ok(Self(path))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn write(&self, name: &str, data: &[u8]) -> Result<PathBuf> {
        let file = self.0.join(name);
        std::fs::write(&file, data)?;
        Ok(file)
    }
}

impl Drop for SafeFolder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::{CRYPT_E_HASH_VALUE, ERROR_ACCESS_DENIED};

    #[test]
    fn results_survive_the_exit_code() {
        let there_and_back = |result| read_exit_code(exit_code(result) as u32);
        assert_eq!(there_and_back(Ok(false)), Ok(false));
        assert_eq!(there_and_back(Ok(true)), Ok(true));
        let denied = there_and_back(Err(ERROR_ACCESS_DENIED.to_hresult().into()));
        assert!(denied.unwrap_err().contains("0x80070005"));
        assert!(there_and_back(Err(CRYPT_E_HASH_VALUE.into())).is_err());
        // Windows Installer returns plain error numbers.
        assert!(read_exit_code(1618).unwrap_err().contains("0x80070652"));
    }

    #[test]
    fn the_folder_is_new_and_goes_away() {
        let parent = std::env::temp_dir();
        let folder = SafeFolder::in_folder(&parent).unwrap();
        let file = folder.write("a.inf", b"x").unwrap();
        assert!(file.is_file());
        assert!(SafeFolder::in_folder(&parent).is_err(), "never reused");
        drop(folder);
        assert!(!file.exists());
        assert!(system_folder().unwrap().join("msiexec.exe").is_file());
        assert!(windows_folder().unwrap().join("INF").is_dir());
    }
}
