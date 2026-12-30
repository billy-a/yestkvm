//! ECDSA P-256 over SHA-256, with Windows' own cryptography.

use sha2::{Digest, Sha256};
use windows::Win32::Security::Cryptography::*;
use windows::core::{PCWSTR, Result};

/// The two coordinates of the point, 32 bytes each.
pub type PublicKey = [u8; 64];

/// A key blob starts with its kind and the size of one number.
const HEADER: usize = 8;

struct Key(BCRYPT_KEY_HANDLE);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: Made by us and destroyed once.
        let _ = unsafe { BCryptDestroyKey(self.0) };
    }
}

impl Key {
    fn import(kind: PCWSTR, magic: u32, numbers: &[u8]) -> Result<Self> {
        let mut blob = Vec::with_capacity(HEADER + numbers.len());
        blob.extend_from_slice(&magic.to_le_bytes());
        blob.extend_from_slice(&32u32.to_le_bytes());
        blob.extend_from_slice(numbers);
        let mut handle = BCRYPT_KEY_HANDLE::default();
        // SAFETY: The blob is read during the call only; Windows checks its size and contents.
        unsafe {
            BCryptImportKeyPair(
                BCRYPT_ECDSA_P256_ALG_HANDLE,
                None,
                kind,
                &raw mut handle,
                &blob,
                0,
            )
        }
        .ok()?;
        Ok(Self(handle))
    }
}

/// Whether `signature` was made for `data` with the private half of `key`.
pub fn is_valid(key: &PublicKey, data: &[u8], signature: &[u8]) -> bool {
    let Ok(key) = Key::import(BCRYPT_ECCPUBLIC_BLOB, BCRYPT_ECDSA_PUBLIC_P256_MAGIC, key) else {
        return false;
    };
    let hash = Sha256::digest(data);
    // SAFETY: Every buffer outlives the call.
    unsafe { BCryptVerifySignature(key.0, None, &hash, signature, BCRYPT_FLAGS(0)) }.is_ok()
}

/// Signs releases. Only the release tool and the tests use it.
pub struct PrivateKey(Key);

impl PrivateKey {
    pub fn generate() -> Result<Self> {
        let mut handle = BCRYPT_KEY_HANDLE::default();
        // SAFETY: The handle is owned by `Key` from here on.
        unsafe {
            BCryptGenerateKeyPair(BCRYPT_ECDSA_P256_ALG_HANDLE, &raw mut handle, 256, 0).ok()?;
            let key = Key(handle);
            BCryptFinalizeKeyPair(key.0, 0).ok()?;
            Ok(Self(key))
        }
    }

    /// The numbers of [`Self::to_bytes`].
    pub fn from_bytes(numbers: &[u8]) -> Result<Self> {
        Key::import(
            BCRYPT_ECCPRIVATE_BLOB,
            BCRYPT_ECDSA_PRIVATE_P256_MAGIC,
            numbers,
        )
        .map(Self)
    }

    /// The public key followed by the secret number, 96 bytes.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let mut blob = vec![0u8; HEADER + 96];
        let mut size = 0;
        // SAFETY: Windows gets the size of the buffer with it.
        unsafe {
            BCryptExportKey(
                self.0.0,
                None,
                BCRYPT_ECCPRIVATE_BLOB,
                Some(&mut blob),
                &raw mut size,
                0,
            )
        }
        .ok()?;
        Ok(blob.split_off(HEADER))
    }

    pub fn public(&self) -> Result<PublicKey> {
        let numbers = self.to_bytes()?;
        Ok(numbers[..64].try_into().expect("a point has 64 bytes"))
    }

    pub fn sign(&self, data: &[u8]) -> Result<Vec<u8>> {
        let hash = Sha256::digest(data);
        let mut signature = vec![0u8; 64];
        let mut size = 0;
        // SAFETY: Every buffer outlives the call and Windows gets their sizes.
        unsafe {
            BCryptSignHash(
                self.0.0,
                None,
                &hash,
                Some(&mut signature),
                &raw mut size,
                BCRYPT_FLAGS(0),
            )
        }
        .ok()?;
        Ok(signature)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_right_key_and_the_same_data_are_valid() {
        let key = PrivateKey::generate().unwrap();
        let public = key.public().unwrap();
        let mut signature = key.sign(b"release").unwrap();
        assert!(is_valid(&public, b"release", &signature));
        assert!(!is_valid(&public, b"releasE", &signature));
        let other = PrivateKey::generate().unwrap().public().unwrap();
        assert!(!is_valid(&other, b"release", &signature));
        signature[10] ^= 1;
        assert!(!is_valid(&public, b"release", &signature));
        assert!(!is_valid(&public, b"release", b""));
        assert!(!is_valid(&[0; 64], b"release", &signature));
    }

    #[test]
    fn a_saved_key_signs_like_before() {
        let key = PrivateKey::generate().unwrap();
        let again = PrivateKey::from_bytes(&key.to_bytes().unwrap()).unwrap();
        let signature = again.sign(b"release").unwrap();
        assert!(is_valid(&key.public().unwrap(), b"release", &signature));
    }

    /// RFC 6979, A.2.5: P-256 with SHA-256 and the message "sample".
    #[test]
    fn a_signature_made_elsewhere_is_understood() {
        let hex = |s: &str| -> Vec<u8> {
            (0..s.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
                .collect()
        };
        let key = hex(
            "60FED4BA255A9D31C961EB74C6356D68C049B8923B61FA6CE669622E60F29FB67903FE1008B8BC99A41AE9E95628BC64F2F1B20C2D7E9F5177A3C294D4462299",
        );
        let signature = hex(
            "EFD48B2AACB6A8FD1140DD9CD45E81D69D2C877B56AAF991C34D0EA84EAF3716F7CB1C942D657C41D436C7A1B6E29F65F3E900DBB9AFF4064DC4AB2F843ACDA8",
        );
        assert!(is_valid(&key.try_into().unwrap(), b"sample", &signature));
    }
}
