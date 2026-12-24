//! Software devices ("root-enumerated"), as Device Manager and `devcon` handle them.

use crate::elevated::{wide, windows_folder};
use windows::Win32::Devices::DeviceAndDriverInstallation::*;
use windows::Win32::Devices::Properties::{DEVPKEY_Device_DriverInfPath, DEVPROPTYPE};
use windows::Win32::Foundation::HWND;
use windows::core::{BOOL, GUID, PCWSTR, Result};

pub struct DeviceKind {
    pub class: GUID,
    pub class_name: &'static str,
    /// The first one is used for a new device.
    pub hardware_ids: &'static [&'static str],
}

struct Device {
    data: SP_DEVINFO_DATA,
    /// Its driver package, such as `oem12.inf`.
    inf: Option<String>,
}

struct DeviceList(HDEVINFO);

impl Drop for DeviceList {
    fn drop(&mut self) {
        // SAFETY: Opened by us and closed once.
        let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}

fn text(bytes: &[u8]) -> Vec<String> {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    units
        .split(|&c| c == 0)
        .filter(|s| !s.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

fn new_data() -> SP_DEVINFO_DATA {
    SP_DEVINFO_DATA {
        cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
        ..Default::default()
    }
}

impl DeviceKind {
    fn list(&self, flags: SETUP_DI_GET_CLASS_DEVS_FLAGS) -> Result<(DeviceList, Vec<Device>)> {
        // SAFETY: Standard enumeration into locals; the list closes itself.
        unsafe {
            let list = SetupDiGetClassDevsW(Some(&self.class), PCWSTR::null(), None, flags)?;
            let list = DeviceList(list);
            let mut devices = Vec::new();
            for index in 0.. {
                let mut data = new_data();
                if SetupDiEnumDeviceInfo(list.0, index, &raw mut data).is_err() {
                    break;
                }
                let mut buf = [0u8; 1024];
                let ids = SetupDiGetDeviceRegistryPropertyW(
                    list.0,
                    &raw const data,
                    SPDRP_HARDWAREID,
                    None,
                    Some(&mut buf),
                    None,
                )
                .map(|()| text(&buf))
                .unwrap_or_default();
                let ours =
                    |id: &String| self.hardware_ids.iter().any(|h| h.eq_ignore_ascii_case(id));
                if !ids.iter().any(ours) {
                    continue;
                }
                let mut buf = [0u8; 512];
                let inf = SetupDiGetDevicePropertyW(
                    list.0,
                    &raw const data,
                    &DEVPKEY_Device_DriverInfPath,
                    &mut DEVPROPTYPE::default(),
                    Some(&mut buf),
                    None,
                    0,
                )
                .ok()
                .and_then(|()| text(&buf).into_iter().next());
                devices.push(Device { data, inf });
            }
            Ok((list, devices))
        }
    }

    /// The device, if Windows has it now.
    pub fn find(&self) -> Option<u32> {
        let (_list, devices) = self.list(DIGCF_PRESENT).ok()?;
        devices.first().map(|d| d.data.DevInst)
    }

    /// Creates the device, without a driver yet.
    pub fn create(&self) -> Result<()> {
        // SAFETY: Standard device creation from locals; the list closes itself.
        unsafe {
            let list = DeviceList(SetupDiCreateDeviceInfoList(Some(&self.class), None)?);
            let mut data = new_data();
            let name = wide(self.class_name);
            SetupDiCreateDeviceInfoW(
                list.0,
                PCWSTR(name.as_ptr()),
                &self.class,
                PCWSTR::null(),
                None,
                DICD_GENERATE_ID,
                Some(&raw mut data),
            )?;
            // A list of strings ends with an empty one.
            let id: Vec<u8> = self.hardware_ids[0]
                .encode_utf16()
                .chain([0, 0])
                .flat_map(u16::to_le_bytes)
                .collect();
            SetupDiSetDeviceRegistryPropertyW(list.0, &raw mut data, SPDRP_HARDWAREID, Some(&id))?;
            SetupDiCallClassInstaller(DIF_REGISTERDEVICE, list.0, Some(&raw const data))
        }
    }

    /// Gives the device the driver of `inf`. Windows checks the signature itself. Returns whether
    /// it has to restart.
    pub fn install_driver(&self, inf: &std::path::Path) -> Result<bool> {
        let id = wide(self.hardware_ids[0]);
        let path = wide(&inf.to_string_lossy());
        let mut restart = BOOL(0);
        // SAFETY: Null-terminated strings that outlive the call.
        unsafe {
            UpdateDriverForPlugAndPlayDevicesW(
                None,
                PCWSTR(id.as_ptr()),
                PCWSTR(path.as_ptr()),
                INSTALLFLAG_FORCE,
                Some(&raw mut restart),
            )
        }?;
        Ok(restart.as_bool())
    }

    /// Removes the devices and their driver packages, also ones that are unplugged or broken.
    /// Returns whether Windows has to restart.
    pub fn remove(&self) -> Result<bool> {
        let (list, devices) = self.list(SETUP_DI_GET_CLASS_DEVS_FLAGS(0))?;
        let mut restart = false;
        let mut packages: Vec<String> = Vec::new();
        for device in devices {
            let mut needed = BOOL(0);
            // SAFETY: The device belongs to `list`, which is still open.
            unsafe {
                DiUninstallDevice(
                    HWND::default(),
                    list.0,
                    &raw const device.data,
                    0,
                    Some(&raw mut needed),
                )
            }?;
            restart |= needed.as_bool();
            packages.extend(device.inf.filter(|inf| is_third_party(inf)));
        }
        drop(list);
        packages.sort();
        packages.dedup();
        for inf in packages {
            let path = windows_folder()?.join("INF").join(inf);
            let path = wide(&path.to_string_lossy());
            let mut needed = BOOL(0);
            // SAFETY: Null-terminated string that outlives the call.
            unsafe {
                DiUninstallDriverW(
                    None,
                    PCWSTR(path.as_ptr()),
                    DIUNINSTALLDRIVER_FLAGS(0),
                    Some(&raw mut needed),
                )
            }?;
            restart |= needed.as_bool();
        }
        Ok(restart)
    }
}

/// Drivers that did not come with Windows are `oem<number>.inf`.
fn is_third_party(inf: &str) -> bool {
    let inf = inf.to_ascii_lowercase();
    inf.strip_prefix("oem")
        .and_then(|rest| rest.strip_suffix(".inf"))
        .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_packages_of_others_are_removed() {
        assert!(is_third_party("oem12.inf"));
        assert!(is_third_party("OEM3.INF"));
        for other in [
            "display.inf",
            "oem.inf",
            r"oem1\..\x.inf",
            "oem1.inf.bak",
            "",
        ] {
            assert!(!is_third_party(other), "{other}");
        }
    }

    #[test]
    fn lists_of_strings_are_split() {
        let raw: Vec<u8> = "Root\\A\0B\0\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(text(&raw), ["Root\\A", "B"]);
    }

    /// Reads only. Every Windows PC with sound has devices of this class.
    #[test]
    fn unknown_devices_are_not_found() {
        let kind = DeviceKind {
            class: GUID_DEVCLASS_MEDIA,
            class_name: "MEDIA",
            hardware_ids: &["YestKvmNoSuchDevice"],
        };
        assert_eq!(kind.find(), None);
    }
}
