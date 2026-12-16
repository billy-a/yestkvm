//! Virtual Display Driver presence (Plug and Play) and installation: the official WinGet
//! package, then the signed `MttVDD.inf` through SetupAPI in an elevated copy of ourselves.
//! No scripts and no PowerShell.

use crate::vdd_display::DriverPresence;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_DEVNODE_STATUS_FLAGS, CM_Enable_DevNode, CM_Get_DevNode_Status, CM_PROB, CR_SUCCESS,
    DICD_GENERATE_ID, DIF_REGISTERDEVICE, DIGCF_PRESENT, DN_STARTED, GUID_DEVCLASS_DISPLAY,
    INSTALLFLAG_FORCE, SP_DEVINFO_DATA, SPDRP_HARDWAREID, SetupDiCallClassInstaller,
    SetupDiCreateDeviceInfoList, SetupDiCreateDeviceInfoW, SetupDiDestroyDeviceInfoList,
    SetupDiEnumDeviceInfo, SetupDiGetClassDevsW, SetupDiGetDeviceRegistryPropertyW,
    SetupDiSetDeviceRegistryPropertyW, UpdateDriverForPlugAndPlayDevicesW,
};
use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED};
use windows::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
use windows::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
use windows::core::{BOOL, PCWSTR, w};

const HARDWARE_ID: &str = r"Root\MttVDD";
const WINGET_ID: &str = "VirtualDrivers.Virtual-Display-Driver";
const WINGET_UPDATE_NOT_APPLICABLE: i32 = 0x8A15_002Bu32 as i32;
const WINGET_ALREADY_INSTALLED: i32 = 0x8A15_0061u32 as i32;
const WINGET_ADMIN_USER_SCOPE_BLOCKED: i32 = 0x8A15_007Du32 as i32;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

struct DevNode {
    instance: u32,
}

/// Finds the present display-class device whose hardware IDs include `Root\MttVDD`.
fn find_devnode() -> Option<DevNode> {
    // SAFETY: Standard SetupAPI enumeration; the list is destroyed before returning.
    unsafe {
        let list = SetupDiGetClassDevsW(
            Some(&GUID_DEVCLASS_DISPLAY),
            PCWSTR::null(),
            None,
            DIGCF_PRESENT,
        )
        .ok()?;
        let mut found = None;
        for index in 0.. {
            let mut data = SP_DEVINFO_DATA {
                cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
                ..Default::default()
            };
            if SetupDiEnumDeviceInfo(list, index, &raw mut data).is_err() {
                break;
            }
            let mut buf = [0u8; 1024];
            if SetupDiGetDeviceRegistryPropertyW(
                list,
                &raw const data,
                SPDRP_HARDWAREID,
                None,
                Some(&mut buf),
                None,
            )
            .is_err()
            {
                continue;
            }
            let ids: Vec<u16> = buf
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            let matches = ids.split(|&c| c == 0).any(|id| {
                let id = String::from_utf16_lossy(id);
                id.eq_ignore_ascii_case(HARDWARE_ID) || id.eq_ignore_ascii_case("MttVDD")
            });
            if matches {
                found = Some(DevNode {
                    instance: data.DevInst,
                });
                break;
            }
        }
        let _ = SetupDiDestroyDeviceInfoList(list);
        found
    }
}

/// Reports whether the driver's device exists and is running.
pub fn driver_presence() -> DriverPresence {
    let Some(node) = find_devnode() else {
        return DriverPresence::Missing {
            package_downloaded: find_signed_inf().is_some(),
        };
    };
    let mut status = CM_DEVNODE_STATUS_FLAGS(0);
    let mut problem = CM_PROB(0);
    // SAFETY: Out-pointers to locals for a devnode we just enumerated.
    let rc = unsafe { CM_Get_DevNode_Status(&raw mut status, &raw mut problem, node.instance, 0) };
    if rc == CR_SUCCESS && status.0 & DN_STARTED.0 != 0 && problem.0 == 0 {
        DriverPresence::Started
    } else {
        DriverPresence::Problem(problem.0)
    }
}

/// Upstream ships the x64 INF under `SignedDrivers\x86` and ARM64 under its own folder.
fn inf_subdir() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        r"SignedDrivers\ARM64\VDD\MttVDD.inf"
    } else {
        r"SignedDrivers\x86\VDD\MttVDD.inf"
    }
}

fn package_roots() -> Vec<PathBuf> {
    let mut parents = Vec::new();
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        parents.push(PathBuf::from(local).join(r"Microsoft\WinGet\Packages"));
    }
    if let Some(program_files) = std::env::var_os("ProgramFiles") {
        parents.push(PathBuf::from(program_files).join(r"WinGet\Packages"));
    }
    let mut roots: Vec<PathBuf> = parents
        .iter()
        .filter_map(|p| std::fs::read_dir(p).ok())
        .flat_map(|entries| entries.flatten())
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with(WINGET_ID))
        })
        .map(|e| e.path())
        .collect();
    roots.sort();
    roots
}

fn find_inf_in(roots: &[PathBuf]) -> Option<PathBuf> {
    roots
        .iter()
        .map(|r| r.join(inf_subdir()))
        .find(|p| p.is_file())
}

/// Locates the signed INF inside the WinGet package, if it has been downloaded.
pub fn find_signed_inf() -> Option<PathBuf> {
    find_inf_in(&package_roots())
}

fn winget_exe() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(|local| PathBuf::from(local).join(r"Microsoft\WindowsApps\winget.exe"))
        .filter(|p| p.exists())
        .unwrap_or_else(|| PathBuf::from("winget.exe"))
}

fn run_winget(user_scope: bool) -> Result<(Option<i32>, String), String> {
    let mut cmd = Command::new(winget_exe());
    cmd.args(["install", "--id", WINGET_ID, "-e"]);
    if user_scope {
        cmd.args(["--scope", "user"]);
    }
    let out = cmd
        .args(["--accept-package-agreements", "--accept-source-agreements"])
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| {
            format!("Could not run winget ({e}). Install App Installer from Microsoft Store.")
        })?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push('\n');
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    Ok((out.status.code(), text))
}

fn classify_winget_result(code: Option<i32>, output: &str) -> Result<(), String> {
    if matches!(
        code,
        Some(0 | WINGET_UPDATE_NOT_APPLICABLE | WINGET_ALREADY_INSTALLED)
    ) {
        return Ok(());
    }
    let line = output
        .lines()
        .map(str::trim)
        .rfind(|l| l.chars().any(char::is_alphanumeric))
        .unwrap_or_default();
    Err(format!(
        "WinGet could not download the Virtual Display Driver (exit code {code:?}). {line}"
    ))
}

/// Downloads the official package. WinGet refuses user scope from an elevated process, so fall
/// back to its default scope there.
fn acquire_package() -> Result<PathBuf, String> {
    if let Some(inf) = find_signed_inf() {
        return Ok(inf);
    }
    let (mut code, mut text) = run_winget(true)?;
    if code == Some(WINGET_ADMIN_USER_SCOPE_BLOCKED) {
        (code, text) = run_winget(false)?;
    }
    classify_winget_result(code, &text)?;
    find_signed_inf()
        .ok_or_else(|| "WinGet finished but MttVDD.inf was not found in the package.".into())
}

/// Runs this executable elevated with `args` and waits for its exit code.
fn run_elevated(args: &str) -> Result<u32, String> {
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
    // SAFETY: All strings outlive the call; the process handle is closed below.
    unsafe {
        ShellExecuteExW(&raw mut info).map_err(|e| {
            if e.code() == ERROR_CANCELLED.to_hresult() {
                "The administrator prompt was cancelled.".to_string()
            } else {
                format!("Could not start the elevated installer: {e}")
            }
        })?;
        let _ = WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 1u32;
        let got = GetExitCodeProcess(info.hProcess, &raw mut code);
        let _ = CloseHandle(info.hProcess);
        got.map_err(|e| format!("installer exit code: {e}"))?;
        Ok(code)
    }
}

/// Creates the root-enumerated `Root\MttVDD` device node, as `devcon install` does.
fn create_root_device() -> Result<(), String> {
    // SAFETY: Standard SetupAPI device creation; the list is destroyed before returning.
    unsafe {
        let list = SetupDiCreateDeviceInfoList(Some(&GUID_DEVCLASS_DISPLAY), None)
            .map_err(|e| format!("SetupDiCreateDeviceInfoList: {e}"))?;
        let mut data = SP_DEVINFO_DATA {
            cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };
        // REG_MULTI_SZ: the ID followed by two terminators.
        let id: Vec<u8> = HARDWARE_ID
            .encode_utf16()
            .chain([0, 0])
            .flat_map(u16::to_le_bytes)
            .collect();
        let result = SetupDiCreateDeviceInfoW(
            list,
            w!("Display"),
            &GUID_DEVCLASS_DISPLAY,
            PCWSTR::null(),
            None,
            DICD_GENERATE_ID,
            Some(&raw mut data),
        )
        .and_then(|()| {
            SetupDiSetDeviceRegistryPropertyW(list, &raw mut data, SPDRP_HARDWAREID, Some(&id))
        })
        .and_then(|()| SetupDiCallClassInstaller(DIF_REGISTERDEVICE, list, Some(&raw const data)))
        .map_err(|e| format!("could not create the virtual display device: {e}"));
        let _ = SetupDiDestroyDeviceInfoList(list);
        result
    }
}

/// Elevated half of the install: enables the device or creates it and binds the signed INF.
/// Windows itself verifies the catalog signature of the INF.
pub fn install_driver_elevated(inf: &Path) -> Result<(), String> {
    let is_vdd_inf = inf
        .file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case("MttVDD.inf"));
    if !is_vdd_inf || !inf.is_file() {
        return Err("expected the path of MttVDD.inf".into());
    }
    match find_devnode() {
        Some(node) => {
            // SAFETY: Enables a devnode we just enumerated; a no-op when already enabled.
            let _ = unsafe { CM_Enable_DevNode(node.instance, 0) };
            if driver_presence() == DriverPresence::Started {
                return Ok(());
            }
        }
        None => create_root_device()?,
    }
    let id = wide(HARDWARE_ID);
    let path = wide(&inf.to_string_lossy());
    let mut reboot = BOOL(0);
    // SAFETY: Null-terminated strings; newdev validates and installs the signed package.
    unsafe {
        UpdateDriverForPlugAndPlayDevicesW(
            None,
            PCWSTR(id.as_ptr()),
            PCWSTR(path.as_ptr()),
            INSTALLFLAG_FORCE,
            Some(&raw mut reboot),
        )
    }
    .map_err(|e| format!("driver installation failed: {e}"))
}

/// Downloads the package if needed, then installs or enables the driver with one UAC prompt.
pub fn install_driver() -> Result<String, String> {
    if driver_presence() == DriverPresence::Started {
        return Ok("Virtual Display Driver is already installed and running.".into());
    }
    let inf = acquire_package()?;
    let code = run_elevated(&format!("stream vdd install-driver \"{}\"", inf.display()))?;
    match driver_presence() {
        DriverPresence::Started => Ok("Virtual Display Driver installed.".into()),
        _ => Err(format!(
            "The driver is not running after installation (installer exit code {code}). Check Device Manager under Display adapters."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_inf_for_this_architecture() {
        let base = std::env::temp_dir().join(format!("yestkvm_inf_test_{}", std::process::id()));
        let inf = base.join(inf_subdir());
        std::fs::create_dir_all(inf.parent().unwrap()).unwrap();
        std::fs::write(&inf, b"").unwrap();
        assert_eq!(find_inf_in(std::slice::from_ref(&base)), Some(inf.clone()));
        std::fs::remove_dir_all(&base).unwrap();
        assert_eq!(find_inf_in(std::slice::from_ref(&base)), None);
    }

    #[test]
    fn winget_results_distinguish_success_from_failure() {
        assert!(classify_winget_result(Some(0), "").is_ok());
        assert!(classify_winget_result(Some(WINGET_ALREADY_INSTALLED), "").is_ok());
        assert!(classify_winget_result(Some(WINGET_UPDATE_NOT_APPLICABLE), "").is_ok());
        let err = classify_winget_result(Some(1), "-\nNo package found.\n").unwrap_err();
        assert!(err.contains("No package found."));
    }

    #[test]
    fn elevated_install_rejects_other_files() {
        assert!(install_driver_elevated(Path::new(r"C:\Windows\notepad.exe")).is_err());
    }
}
