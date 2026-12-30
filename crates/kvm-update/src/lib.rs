//! Finds a newer release on GitHub and starts its installer.
//!
//! A release has a list with the hash of every file, `SHA256SUMS.txt`, and `SHA256SUMS.txt.sig`,
//! made with a key that is not on GitHub. Nothing is started unless the signature fits the list and
//! the installer fits its hash there, so somebody who gets into the GitHub account can't send an
//! update. See `docs/RELEASE_GUIDE.md`.

#[cfg(not(target_os = "windows"))]
#[path = "elsewhere.rs"]
mod install;
#[cfg(target_os = "windows")]
mod install;
#[cfg(target_os = "windows")]
pub mod signature;

pub use install::{Installer, clean_up, download, installed_here};

use semver::Version;
use std::path::PathBuf;

pub const HOST: &str = "github.com";
pub const PROJECT: &str = "/billy-a/yestkvm";
const LIST: &str = "SHA256SUMS.txt";
const SIGNATURE: &str = "SHA256SUMS.txt.sig";

/// Where releases come from.
pub enum Source {
    GitHub,
    /// A folder with the files of one release, to try an update before it is published. They have
    /// to be signed like any other.
    Folder(PathBuf),
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::GitHub => write!(f, "{HOST}{PROJECT}"),
            Self::Folder(folder) => folder.display().fmt(f),
        }
    }
}

impl Source {
    /// The folder in `YESTKVM_UPDATE_FOLDER`, or GitHub if there is none.
    pub fn from_environment() -> Self {
        std::env::var_os("YESTKVM_UPDATE_FOLDER")
            .map(PathBuf::from)
            .filter(|folder| folder.is_dir())
            .map_or(Self::GitHub, Self::Folder)
    }

    /// A file of the release that GitHub calls the latest, which is never a pre-release.
    fn latest(&self, file: &str) -> Result<Vec<u8>, String> {
        self.read(file, "latest/download", &mut |_, _| {})
    }

    fn read(
        &self,
        file: &str,
        place: &str,
        progress: &mut dyn FnMut(usize, Option<usize>),
    ) -> Result<Vec<u8>, String> {
        match self {
            Self::GitHub => kvm_drivers::download(
                HOST,
                &format!("{PROJECT}/releases/{place}/{file}"),
                progress,
            ),
            Self::Folder(folder) => {
                std::fs::read(folder.join(file)).map_err(|e| format!("{file}: {e}"))
            }
        }
    }
}

/// A newer version whose list has a good signature.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    pub sha256: [u8; 32],
}

impl Release {
    fn file(&self) -> String {
        installer_name(&self.version)
    }

    /// The page with what is new.
    pub fn page(&self) -> String {
        format!("https://{HOST}{PROJECT}/releases/tag/v{}", self.version)
    }
}

fn installer_name(version: &Version) -> String {
    format!("yestkvm-{version}-windows-x86_64-setup.exe")
}

fn parse_hash(text: &str) -> Option<[u8; 32]> {
    let mut hash = [0; 32];
    if text.len() != 64 || !text.is_ascii() {
        return None;
    }
    for (byte, digits) in hash.iter_mut().zip(text.as_bytes().chunks(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()?;
    }
    Some(hash)
}

/// The installer in a list that `sha256sum` wrote.
fn find_installer(list: &str) -> Option<Release> {
    list.lines().find_map(|line| {
        let (hash, name) = line.split_once(' ')?;
        let name = name.trim_start_matches([' ', '*']).trim_end();
        let version = name
            .strip_prefix("yestkvm-")?
            .strip_suffix("-windows-x86_64-setup.exe")?;
        Some(Release {
            version: Version::parse(version).ok()?,
            sha256: parse_hash(hash)?,
        })
    })
}

/// The latest release if it is newer than `current`.
pub fn check(source: &Source, current: &str) -> Result<Option<Release>, String> {
    #[cfg(target_os = "windows")]
    {
        check_with(source, current, &PUBLIC_KEY)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (source, current);
        Ok(None)
    }
}

/// Belongs to the private key that `examples/sign_release.rs` made.
#[cfg(target_os = "windows")]
pub const PUBLIC_KEY: signature::PublicKey = [
    0xec, 0xef, 0x23, 0x6a, 0x2d, 0xb7, 0xcb, 0x79, 0x17, 0xba, 0xe2, 0x60, 0x61, 0xb6, 0x2a, 0xed,
    0x3c, 0x4f, 0x37, 0x2f, 0x40, 0x57, 0xae, 0x0e, 0x5a, 0xb8, 0x16, 0xf3, 0xa5, 0x71, 0x86, 0x55,
    0xec, 0x02, 0xbe, 0x67, 0xeb, 0x50, 0xdf, 0x0d, 0x6d, 0x07, 0x88, 0x82, 0x4e, 0x52, 0x6e, 0x54,
    0x3d, 0xef, 0x6b, 0x52, 0x66, 0x07, 0xa8, 0xf6, 0x07, 0x5f, 0x5b, 0x8d, 0x37, 0xb1, 0x01, 0x06,
];

#[cfg(target_os = "windows")]
fn check_with(
    source: &Source,
    current: &str,
    key: &signature::PublicKey,
) -> Result<Option<Release>, String> {
    let current = Version::parse(current).map_err(|e| format!("version {current}: {e}"))?;
    let list = source.latest(LIST)?;
    // Releases up to 1.0 have no installer that can be found here.
    let Some(release) =
        find_installer(&String::from_utf8_lossy(&list)).filter(|release| release.version > current)
    else {
        return Ok(None);
    };
    let signature = source.latest(SIGNATURE)?;
    if !signature::is_valid(key, &list, &signature) {
        return Err(format!(
            "The signature of version {} is wrong, so it is not offered.",
            release.version
        ));
    }
    Ok(Some(release))
}

#[cfg(all(test, target_os = "windows"))]
mod tests;
