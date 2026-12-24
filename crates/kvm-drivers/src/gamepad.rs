//! ViGEmBus by Nefarius. 1.22.0 is its last version, and the same file that WinGet installs.

use crate::download::Source;
use crate::elevated::{self, SafeFolder, wide};
use crate::{Driver, DriverState};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;
use windows::Win32::Foundation::{ERROR_SUCCESS, ERROR_UNKNOWN_PRODUCT};
use windows::Win32::System::ApplicationInstallationAndServicing::{
    INSTALLPROPERTY_INSTALLEDPRODUCTNAME, MsiEnumProductsW, MsiGetProductInfoW,
};
use windows::core::{PCWSTR, PWSTR, Result};

pub const SOURCE: Source = Source {
    host: "github.com",
    path: "/nefarius/ViGEmBus/releases/download/v1.22.0/ViGEmBus_1.22.0_x64_x86_arm64.exe",
    file: "ViGEmBus_1.22.0_x64_x86_arm64.exe",
    sha256: [
        0x89, 0x22, 0x0a, 0x78, 0x65, 0x07, 0x6b, 0x34, 0x28, 0x92, 0xf9, 0x88, 0x65, 0xf3, 0x49,
        0x9f, 0xb7, 0xc4, 0xcf, 0xd6, 0x73, 0x15, 0x9e, 0x89, 0xd3, 0x52, 0xc3, 0x60, 0xfd, 0x01,
        0x4c, 0x6a,
    ],
    website: "github.com/nefarius/ViGEmBus/releases",
};

const PRODUCT_NAME: &str = "ViGEm Bus Driver";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn state() -> DriverState {
    if kvm_gamepad::driver_ready() {
        DriverState::Installed
    } else if product_code().is_some() {
        DriverState::NeedsRestart
    } else {
        DriverState::NotInstalled
    }
}

pub fn install() -> std::result::Result<(), String> {
    let file = SOURCE.fetch()?;
    let args = format!(
        "drivers elevated install {} \"{}\"",
        Driver::Gamepad.name(),
        file.display()
    );
    elevated::run(&args).and_then(elevated::read_exit_code)?;
    let _ = std::fs::remove_file(&file);
    Ok(())
}

/// Runs an installer without a window. Its exit code says whether Windows has to restart.
fn run_silently(program: &Path, args: &[&str]) -> Result<bool> {
    let status = Command::new(program)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .status()?;
    elevated::restart_needed(status.code().unwrap_or(1) as u32)
}

pub fn install_elevated(setup: &Path) -> Result<bool> {
    let setup = SOURCE.read_checked(setup)?;
    let folder = SafeFolder::new()?;
    let setup = folder.write(SOURCE.file, &setup)?;
    run_silently(&setup, &["/exenoui", "/qn", "/norestart"])
}

pub fn uninstall() -> std::result::Result<bool, String> {
    if product_code().is_none() {
        return Err(format!(
            "Yest KVM can't remove this one. Look for {PRODUCT_NAME} in Windows Settings > Apps."
        ));
    }
    let args = format!("drivers elevated uninstall {}", Driver::Gamepad.name());
    elevated::run(&args).and_then(elevated::read_exit_code)
}

pub fn uninstall_elevated() -> Result<bool> {
    let code = product_code().ok_or(ERROR_UNKNOWN_PRODUCT)?;
    let msiexec = elevated::system_folder()?.join("msiexec.exe");
    run_silently(&msiexec, &["/x", &code, "/qn", "/norestart"])
}

/// Product code of the installed version, whichever it is.
fn product_code() -> Option<String> {
    installed_products()
        .find(|(_, name)| name.starts_with(PRODUCT_NAME))
        .map(|(code, _)| code)
}

fn installed_products() -> impl Iterator<Item = (String, String)> {
    (0..).map_while(|index| {
        // A product code has 38 characters.
        let mut code = [0u16; 39];
        // SAFETY: The buffer has the documented size.
        let found = unsafe { MsiEnumProductsW(index, PWSTR(code.as_mut_ptr())) };
        (found == ERROR_SUCCESS.0).then(|| {
            let code = String::from_utf16_lossy(&code[..38]);
            let name = product_name(&code).unwrap_or_default();
            (code, name)
        })
    })
}

fn product_name(code: &str) -> Option<String> {
    let code = wide(code);
    let mut name = [0u16; 256];
    let mut len = name.len() as u32;
    // SAFETY: `len` is the size of the buffer and gets the length of the text.
    let result = unsafe {
        MsiGetProductInfoW(
            PCWSTR(code.as_ptr()),
            INSTALLPROPERTY_INSTALLEDPRODUCTNAME,
            Some(PWSTR(name.as_mut_ptr())),
            Some(&raw mut len),
        )
    };
    (result == ERROR_SUCCESS.0).then(|| String::from_utf16_lossy(&name[..len as usize]))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads only.
    #[test]
    fn installed_products_have_a_code() {
        for (code, _) in installed_products().take(5) {
            assert!(code.starts_with('{') && code.ends_with('}'), "{code}");
        }
    }

    #[test]
    fn the_exit_code_of_a_program_is_understood() {
        let cmd = elevated::system_folder().unwrap().join("cmd.exe");
        assert!(!run_silently(&cmd, &["/c", "exit 0"]).unwrap());
        assert!(run_silently(&cmd, &["/c", "exit 3010"]).unwrap());
        assert!(run_silently(&cmd, &["/c", "exit 1603"]).is_err());
    }
}
