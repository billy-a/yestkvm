//! Files from the internet.

use crate::elevated::wide;
use sha2::{Digest, Sha256};
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::CRYPT_E_HASH_VALUE;
use windows::Win32::Networking::WinHttp::*;
use windows::core::{PCWSTR, Result, w};

pub struct Source {
    pub host: &'static str,
    pub path: &'static str,
    pub file: &'static str,
    pub sha256: [u8; 32],
    /// Where the user can get it by hand.
    pub website: &'static str,
}

const MOST_BYTES: usize = 64 * 1024 * 1024;
const ONE_MINUTE_MS: i32 = 60_000;

struct Handle(*mut c_void);

impl Handle {
    fn new(raw: *mut c_void) -> Result<Self> {
        if raw.is_null() {
            return Err(windows::core::Error::from_thread());
        }
        Ok(Self(raw))
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: Opened by us and closed once.
        let _ = unsafe { WinHttpCloseHandle(self.0) };
    }
}

impl Source {
    fn matches(&self, data: &[u8]) -> bool {
        Sha256::digest(data)[..] == self.sha256
    }

    /// Reads `file` once and only returns it when it is the expected one.
    pub fn read_checked(&self, file: &Path) -> Result<Vec<u8>> {
        let data = std::fs::read(file)?;
        if !self.matches(&data) {
            return Err(CRYPT_E_HASH_VALUE.into());
        }
        Ok(data)
    }

    /// Downloads it into the folder of Yest KVM, unless it is there already.
    pub fn fetch(&self) -> std::result::Result<PathBuf, String> {
        let folder = std::env::var_os("LOCALAPPDATA")
            .map(|dir| PathBuf::from(dir).join("yestkvm").join("downloads"))
            .ok_or("LOCALAPPDATA is not set")?;
        let file = folder.join(self.file);
        if self.read_checked(&file).is_ok() {
            return Ok(file);
        }
        let by_hand = format!("You can also get it from {}.", self.website);
        let data = self
            .get()
            .map_err(|e| format!("The download failed: {}. {by_hand}", e.message()))?;
        if !self.matches(&data) {
            return Err(format!(
                "The downloaded file is not the expected one, so it was not used. {by_hand}"
            ));
        }
        std::fs::create_dir_all(&folder)
            .and_then(|()| std::fs::write(&file, data))
            .map_err(|e| format!("Could not save the download: {e}"))?;
        Ok(file)
    }

    fn get(&self) -> Result<Vec<u8>> {
        get(self.host, self.path, &mut |_, _| {})
    }
}

/// Reads `https://host/path`. `progress` gets the bytes that are there and how many it will be, if
/// the server says so.
pub fn get(
    host: &str,
    path: &str,
    progress: &mut dyn FnMut(usize, Option<usize>),
) -> Result<Vec<u8>> {
    let (host, path) = (wide(host), wide(path));
    // SAFETY: The strings and handles outlive every call that uses them.
    unsafe {
        let session = Handle::new(WinHttpOpen(
            w!("yestkvm"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        ))?;
        WinHttpSetTimeouts(
            session.0,
            ONE_MINUTE_MS,
            ONE_MINUTE_MS,
            ONE_MINUTE_MS,
            ONE_MINUTE_MS,
        )?;
        let server = Handle::new(WinHttpConnect(
            session.0,
            PCWSTR(host.as_ptr()),
            INTERNET_DEFAULT_HTTPS_PORT,
            0,
        ))?;
        let request = Handle::new(WinHttpOpenRequest(
            server.0,
            w!("GET"),
            PCWSTR(path.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        ))?;
        WinHttpSendRequest(request.0, None, None, 0, 0, 0)?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut())?;
        let (mut status, mut size) = (0u32, 4u32);
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&raw mut status).cast()),
            &raw mut size,
            std::ptr::null_mut(),
        )?;
        if status != 200 {
            return Err(std::io::Error::other(format!("the server answered {status}")).into());
        }
        let (mut length, mut size) = (0u32, 4u32);
        let length = WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&raw mut length).cast()),
            &raw mut size,
            std::ptr::null_mut(),
        )
        .ok()
        .map(|()| length as usize);
        let mut data = Vec::new();
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let mut read = 0u32;
            WinHttpReadData(
                request.0,
                chunk.as_mut_ptr().cast(),
                chunk.len() as u32,
                &raw mut read,
            )?;
            if read == 0 {
                return Ok(data);
            }
            data.extend_from_slice(&chunk[..read as usize]);
            progress(data.len(), length);
            if data.len() > MOST_BYTES {
                return Err(std::io::Error::other("the file is too large").into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: Source = Source {
        host: "example.invalid",
        path: "/",
        file: "x",
        sha256: [0; 32],
        website: "",
    };

    #[test]
    fn a_changed_file_is_refused() {
        let file = std::env::temp_dir().join(format!("yestkvm-hash-{}", std::process::id()));
        std::fs::write(&file, b"driver").unwrap();
        let good = Source {
            sha256: Sha256::digest(b"driver").into(),
            ..SOURCE
        };
        assert_eq!(good.read_checked(&file).unwrap(), b"driver");
        std::fs::write(&file, b"drivel").unwrap();
        let err = good.read_checked(&file).unwrap_err();
        assert_eq!(err.code(), CRYPT_E_HASH_VALUE);
        std::fs::remove_file(&file).unwrap();
    }

    /// Downloads both files from their makers and checks that they are still the known ones.
    #[test]
    #[ignore = "needs the internet"]
    fn the_files_of_the_makers_are_the_known_ones() {
        for source in [&crate::microphone::SOURCE, &crate::gamepad::SOURCE] {
            let data = source.get().unwrap();
            assert!(source.matches(&data), "{} changed", source.file);
        }
    }
}
