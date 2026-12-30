//! Signs the list of files of a release, so that Yest KVM accepts it as an update:
//! `cargo run -p kvm-update --example sign_release -- sign SHA256SUMS.txt`
//!
//! The private key is in the Credential Manager of the PC that makes the releases, and nowhere on
//! GitHub. Without it no installed copy accepts an update anymore, so keep a backup.

#[cfg(target_os = "windows")]
fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["new-key"] => key::new(),
        ["public-key"] => key::show_public(),
        ["back-up", file] => key::back_up(file),
        ["restore", file] => key::restore(file),
        ["sign", file] => key::sign(file),
        _ => Err(
            "usage: new-key | public-key | back-up <file> | restore <file> | sign <file>".into(),
        ),
    }
}

#[cfg(not(target_os = "windows"))]
fn main() {
    eprintln!("Releases are signed on Windows.");
}

#[cfg(target_os = "windows")]
mod key {
    use kvm_update::signature::{PrivateKey, is_valid};
    use windows::Win32::Security::Credentials::*;
    use windows::core::{PWSTR, w};

    const NAME: windows::core::PCWSTR = w!("Yest KVM release key");

    fn text(e: windows::core::Error) -> String {
        e.message()
    }

    fn load() -> Result<PrivateKey, String> {
        let mut found = std::ptr::null_mut();
        // SAFETY: Windows fills `found`, which is read before it is freed.
        unsafe {
            CredReadW(NAME, CRED_TYPE_GENERIC, None, &raw mut found).map_err(|e| {
                format!(
                    "No key on this PC, see `new-key` and `restore`: {}",
                    text(e)
                )
            })?;
            let blob = std::slice::from_raw_parts(
                (*found).CredentialBlob,
                (*found).CredentialBlobSize as usize,
            );
            let key = PrivateKey::from_bytes(blob).map_err(text);
            CredFree(found.cast());
            key
        }
    }

    fn save(key: &PrivateKey) -> Result<(), String> {
        if load().is_ok() {
            return Err("There is a key on this PC already.".into());
        }
        let mut numbers = key.to_bytes().map_err(text)?;
        let credential = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: PWSTR(NAME.0.cast_mut()),
            CredentialBlobSize: numbers.len() as u32,
            CredentialBlob: numbers.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            ..Default::default()
        };
        // SAFETY: Everything `credential` points to outlives the call.
        unsafe { CredWriteW(&raw const credential, 0) }.map_err(text)
    }

    pub fn new() -> Result<(), String> {
        save(&PrivateKey::generate().map_err(text)?)?;
        show_public()
    }

    /// For `PUBLIC_KEY` in `src/lib.rs`.
    pub fn show_public() -> Result<(), String> {
        println!("{:?}", load()?.public().map_err(text)?);
        Ok(())
    }

    pub fn back_up(file: &str) -> Result<(), String> {
        let hex: String = load()?
            .to_bytes()
            .map_err(text)?
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        std::fs::write(file, hex).map_err(|e| format!("{file}: {e}"))?;
        println!("Anybody with {file} can sign updates. Move it to a safe place, off this PC.");
        Ok(())
    }

    pub fn restore(file: &str) -> Result<(), String> {
        let hex = std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
        let hex = hex.trim();
        let numbers: Option<Vec<u8>> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
            .collect();
        let numbers = numbers.ok_or("This is not a backup of the key.")?;
        save(&PrivateKey::from_bytes(&numbers).map_err(text)?)?;
        show_public()
    }

    /// Writes the signature next to `file`.
    pub fn sign(file: &str) -> Result<(), String> {
        let key = load()?;
        let data = std::fs::read(file).map_err(|e| format!("{file}: {e}"))?;
        let signature = key.sign(&data).map_err(text)?;
        if !is_valid(&kvm_update::PUBLIC_KEY, &data, &signature) {
            return Err("This key is not the one that Yest KVM knows.".into());
        }
        let to = format!("{file}.sig");
        std::fs::write(&to, signature).map_err(|e| format!("{to}: {e}"))?;
        println!("{to}");
        Ok(())
    }
}
