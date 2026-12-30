use crate::{Release, Source};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::Read;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
use windows::core::{HSTRING, w};

/// `AppId` in `packaging/inno/yestkvm.iss` and the ending that Inno Setup gives it.
const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{44ED82D9-961A-4EF1-AD76-C2F6F73B12C5}_is1";
/// Others may read the file, but not change, move or delete it.
const FILE_SHARE_READ: u32 = 1;

fn folder() -> Result<PathBuf, String> {
    std::env::var_os("LOCALAPPDATA")
        .map(|dir| PathBuf::from(dir).join("yestkvm").join("updates"))
        .ok_or_else(|| "LOCALAPPDATA is not set".into())
}

/// Deletes the installers of earlier updates.
pub fn clean_up() {
    if let Ok(folder) = folder() {
        let _ = std::fs::remove_dir_all(folder);
    }
}

/// Whether this program was put here by the installer, so that a new one replaces it. The portable
/// version, Scoop and a copy elsewhere are updated by hand.
pub fn installed_here() -> bool {
    let mut path = [0u16; 1024];
    let mut size = std::mem::size_of_val(&path) as u32;
    // SAFETY: Windows gets the size of the buffer with it and ends the text with a zero.
    let found = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(UNINSTALL_KEY),
            w!("InstallLocation"),
            RRF_RT_REG_SZ,
            None,
            Some(path.as_mut_ptr().cast()),
            Some(&raw mut size),
        )
    };
    if found != ERROR_SUCCESS {
        return false;
    }
    let length = path.iter().position(|c| *c == 0).unwrap_or(path.len());
    let installed = PathBuf::from(String::from_utf16_lossy(&path[..length]));
    std::env::current_exe().is_ok_and(|exe| is_in(&exe, &installed))
}

fn is_in(exe: &Path, folder: &Path) -> bool {
    match (
        exe.parent().map(std::fs::canonicalize),
        std::fs::canonicalize(folder),
    ) {
        (Some(Ok(here)), Ok(folder)) => here == folder,
        _ => false,
    }
}

/// A checked installer. Nobody can change the file while this exists.
#[derive(Debug)]
pub struct Installer {
    path: PathBuf,
    _open: File,
}

/// Downloads the installer of `release` and checks it.
pub fn download(
    source: &Source,
    release: &Release,
    progress: &mut dyn FnMut(usize, Option<usize>),
) -> Result<Installer, String> {
    download_to(source, release, &folder()?, progress)
}

pub(crate) fn download_to(
    source: &Source,
    release: &Release,
    folder: &Path,
    progress: &mut dyn FnMut(usize, Option<usize>),
) -> Result<Installer, String> {
    let place = format!("download/v{}", release.version);
    let data = source.read(&release.file(), &place, progress)?;
    let path = folder.join(release.file());
    let save = |e: std::io::Error| format!("Could not save the download: {e}");
    std::fs::create_dir_all(folder).map_err(save)?;
    std::fs::write(&path, data).map_err(save)?;
    // What gets started is what is on the disk, so that is what counts.
    let mut open = File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(&path)
        .map_err(save)?;
    let mut saved = Vec::new();
    open.read_to_end(&mut saved).map_err(save)?;
    if Sha256::digest(&saved)[..] != release.sha256 {
        drop(open);
        let _ = std::fs::remove_file(&path);
        return Err("The downloaded file is not the expected one, so it was not used.".into());
    }
    Ok(Installer { path, _open: open })
}

impl Installer {
    /// Starts it. It waits until Yest KVM has quit, replaces it and opens it again. Keep `self`
    /// until then.
    pub fn start(&self) -> Result<(), String> {
        let app = std::env::current_exe().map_err(|e| e.to_string())?;
        std::process::Command::new(&self.path)
            .args(["/SILENT", "/SP-", "/NORESTART", "/UPDATE=1"])
            .arg(format!("/APP={}", app.display()))
            .spawn()
            .map(drop)
            .map_err(|e| format!("Could not start the installer: {e}"))
    }

    #[cfg(test)]
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_folder_of_the_installer_counts() {
        let exe = std::env::current_exe().unwrap();
        let here = exe.parent().unwrap();
        assert!(is_in(&exe, here));
        let with_slash = PathBuf::from(format!("{}\\", here.display()).to_uppercase());
        assert!(is_in(&exe, &with_slash));
        assert!(!is_in(&exe, here.parent().unwrap()));
        assert!(!is_in(&exe, Path::new(r"C:\does not exist")));
        assert!(!installed_here(), "tests don't run from the installation");
    }
}
