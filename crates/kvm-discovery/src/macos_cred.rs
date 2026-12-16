//! macOS Keychain secret storage backend backed by `/usr/bin/security`.
//!
//! Stores static X25519 keys and pinned TOFU peers in the user login Keychain under service
//! `dev.yestkvm.keystore`, avoiding plaintext configuration secrets.

use crate::{DiscoveryError, SecretStore};
use std::fmt::Write as _;
use std::process::Command;

const KEYCHAIN_SERVICE: &str = "dev.yestkvm.keystore";

/// Keychain-backed [`SecretStore`] implementation for macOS.
#[derive(Debug, Default)]
pub struct MacosKeychainStore;

impl MacosKeychainStore {
    pub fn new() -> Self {
        Self
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn decode_hex(raw: &str) -> Result<Vec<u8>, DiscoveryError> {
    let trimmed = raw.trim();
    if !trimmed.len().is_multiple_of(2) {
        return Err(DiscoveryError::SecretStore(
            "odd-length hex secret in Keychain".into(),
        ));
    }
    let mut out = Vec::with_capacity(trimmed.len() / 2);
    for pair in trimmed.as_bytes().as_chunks::<2>().0 {
        let hex = std::str::from_utf8(pair)
            .map_err(|e| DiscoveryError::SecretStore(format!("invalid UTF-8 hex secret: {e}")))?;
        let byte = u8::from_str_radix(hex, 16)
            .map_err(|e| DiscoveryError::SecretStore(format!("invalid hex secret byte: {e}")))?;
        out.push(byte);
    }
    Ok(out)
}

impl SecretStore for MacosKeychainStore {
    fn store_secret(&mut self, key: &str, value: &[u8]) -> Result<(), DiscoveryError> {
        let encoded = encode_hex(value);
        let output = Command::new("/usr/bin/security")
            .args([
                "add-generic-password",
                "-U",
                "-a",
                key,
                "-s",
                KEYCHAIN_SERVICE,
                "-w",
                &encoded,
            ])
            .output()
            .map_err(|e| DiscoveryError::SecretStore(format!("spawn security CLI: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(DiscoveryError::SecretStore(format!(
                "Keychain store failed for '{key}': {}",
                stderr.trim()
            )));
        }
        Ok(())
    }

    fn load_secret(&self, key: &str) -> Result<Option<Vec<u8>>, DiscoveryError> {
        let output = Command::new("/usr/bin/security")
            .args([
                "find-generic-password",
                "-a",
                key,
                "-s",
                KEYCHAIN_SERVICE,
                "-w",
            ])
            .output()
            .map_err(|e| DiscoveryError::SecretStore(format!("spawn security CLI: {e}")))?;
        if !output.status.success() {
            // Exit status 44 (`errSecItemNotFound`) returns None cleanly without erroring.
            if output.status.code() == Some(44) {
                return Ok(None);
            }
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.contains("could not be found") {
                return Ok(None);
            }
            return Err(DiscoveryError::SecretStore(format!(
                "Keychain load failed for '{key}': {}",
                stderr.trim()
            )));
        }
        let raw = String::from_utf8_lossy(&output.stdout);
        decode_hex(&raw).map(Some)
    }

    fn delete_secret(&mut self, key: &str) -> Result<(), DiscoveryError> {
        let output = Command::new("/usr/bin/security")
            .args(["delete-generic-password", "-a", key, "-s", KEYCHAIN_SERVICE])
            .output()
            .map_err(|e| DiscoveryError::SecretStore(format!("spawn security CLI: {e}")))?;
        if !output.status.success() && output.status.code() != Some(44) {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if !stderr.contains("could not be found") {
                return Err(DiscoveryError::SecretStore(format!(
                    "Keychain delete failed for '{key}': {}",
                    stderr.trim()
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keychain_hex_encoding_roundtrips_binary_keys() {
        let bytes = [0x00u8, 0x7f, 0x80, 0xff, 0x42, 0x13];
        let hex = encode_hex(&bytes);
        assert_eq!(hex, "007f80ff4213");
        assert_eq!(decode_hex(&hex).unwrap(), bytes);
    }
}
