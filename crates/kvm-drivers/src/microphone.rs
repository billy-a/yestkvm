//! VB-CABLE by VB-Audio. Its maker allows other programs to install it silently as long as users
//! can tell where it comes from and that it is donationware, which the settings page says:
//! <https://vb-audio.com/Services/licensing.htm>.

use crate::device::DeviceKind;
use crate::download::Source;
use crate::elevated::{self, SafeFolder};
use crate::{Driver, DriverState};
use kvm_audio::DefaultDevices;
use std::io::{Cursor, Read};
use std::path::Path;
use std::time::{Duration, Instant};
use windows::Win32::Devices::DeviceAndDriverInstallation::GUID_DEVCLASS_MEDIA;
use windows::core::Result;

pub const SOURCE: Source = Source {
    host: "download.vb-audio.com",
    path: "/Download_CABLE/VBCABLE_Driver_Pack46.zip",
    file: "VBCABLE_Driver_Pack46.zip",
    sha256: [
        0xbc, 0x44, 0xe8, 0x97, 0x41, 0x91, 0xa5, 0xa2, 0x42, 0x7d, 0x6c, 0x97, 0x9e, 0x2d, 0xab,
        0x08, 0xdb, 0xb0, 0x99, 0x25, 0xf3, 0xf4, 0x35, 0xdf, 0xa2, 0xf0, 0xba, 0x3e, 0x45, 0xb6,
        0xeb, 0x90,
    ],
    website: "www.vb-cable.com",
};

const DEVICE: DeviceKind = DeviceKind {
    class: GUID_DEVCLASS_MEDIA,
    class_name: "MEDIA",
    hardware_ids: &["VBAudioVACWDM"],
};

const INF: &str = "vbMmeCable64_win10.inf";
/// What the driver for Windows 10 and later consists of.
const FILES: [&str; 4] = [
    INF,
    "vbaudio_cable64_win10.cat",
    "vbaudio_cable64_win10.sys",
    "vbaudio_cable64arm_win10.sys",
];

pub fn state() -> DriverState {
    if DEVICE.find().is_none() {
        DriverState::NotInstalled
    } else if kvm_audio::virtual_microphone().is_some() {
        DriverState::Installed
    } else {
        DriverState::NeedsRestart
    }
}

pub fn install() -> std::result::Result<(), String> {
    let file = SOURCE.fetch()?;
    let before = DefaultDevices::read();
    let args = format!(
        "drivers elevated install {} \"{}\"",
        Driver::Microphone.name(),
        file.display()
    );
    elevated::run(&args).and_then(elevated::read_exit_code)?;
    let _ = std::fs::remove_file(&file);

    let until = |done: &dyn Fn() -> bool, limit| {
        let start = Instant::now();
        while !done() && start.elapsed() < limit {
            std::thread::sleep(Duration::from_millis(250));
        }
    };
    until(
        &|| kvm_audio::virtual_microphone().is_some(),
        Duration::from_secs(10),
    );
    // Windows makes a new sound device the default one, sometimes only after a moment.
    for _ in 0..3 {
        before.put_back();
        std::thread::sleep(Duration::from_secs(1));
    }
    before.put_back();
    Ok(())
}

/// The files of the driver from the package of VB-Audio.
fn unpack(package: &[u8]) -> Result<Vec<(&'static str, Vec<u8>)>> {
    let broken = |e: zip::result::ZipError| std::io::Error::other(e.to_string());
    let mut package = zip::ZipArchive::new(Cursor::new(package)).map_err(broken)?;
    FILES
        .into_iter()
        .map(|name| {
            let mut data = Vec::new();
            package
                .by_name(name)
                .map_err(broken)?
                .read_to_end(&mut data)?;
            Ok((name, data))
        })
        .collect()
}

pub fn install_elevated(package: &Path) -> Result<bool> {
    let package = SOURCE.read_checked(package)?;
    let folder = SafeFolder::new()?;
    for (name, data) in unpack(&package)? {
        folder.write(name, &data)?;
    }
    let is_new = DEVICE.find().is_none();
    if is_new {
        DEVICE.create()?;
    }
    let result = DEVICE.install_driver(&folder.path().join(INF));
    if result.is_err() && is_new {
        let _ = DEVICE.remove();
    }
    result
}

pub fn uninstall() -> std::result::Result<bool, String> {
    let args = format!("drivers elevated uninstall {}", Driver::Microphone.name());
    elevated::run(&args).and_then(elevated::read_exit_code)
}

pub fn uninstall_elevated() -> Result<bool> {
    DEVICE.remove()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "needs the internet"]
    fn the_package_has_the_driver_for_windows_10_and_later() {
        let file = SOURCE.fetch().unwrap();
        let package = SOURCE.read_checked(&file).unwrap();
        std::fs::remove_file(file).unwrap();
        let files = unpack(&package).unwrap();
        let inf = String::from_utf8_lossy(&files[0].1);
        assert!(inf.contains(DEVICE.hardware_ids[0]));
        for (name, _) in &files[1..] {
            assert!(inf.contains(name), "{name}");
        }
    }
}
