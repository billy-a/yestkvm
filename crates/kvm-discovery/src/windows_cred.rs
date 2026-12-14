use crate::{DiscoveryError, NetworkProfileStatus, SecretStore};
use windows::Win32::Foundation::{ERROR_NOT_FOUND, GetLastError, RPC_E_CHANGED_MODE};
use windows::Win32::Networking::NetworkListManager::{
    INetwork, INetworkListManager, NLM_ENUM_NETWORK_CONNECTED,
    NLM_NETWORK_CATEGORY_DOMAIN_AUTHENTICATED, NLM_NETWORK_CATEGORY_PRIVATE,
    NLM_NETWORK_CATEGORY_PUBLIC, NetworkListManager,
};
use windows::Win32::Security::Credentials::{
    CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree, CredReadW,
    CredWriteW,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::core::{PCWSTR, PWSTR};

/// Encrypted Windows Credential Manager backend for identity keys and pinned peers.
pub struct WindowsCredentialStore {
    prefix: String,
}

impl WindowsCredentialStore {
    pub fn new() -> Self {
        Self {
            prefix: "yestkvm:".into(),
        }
    }

    pub fn format_target_name(&self, key: &str) -> String {
        format!("{}{}", self.prefix, key)
    }
}

impl Default for WindowsCredentialStore {
    fn default() -> Self {
        Self::new()
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

impl SecretStore for WindowsCredentialStore {
    fn store_secret(&mut self, key: &str, value: &[u8]) -> Result<(), DiscoveryError> {
        let mut target_w = to_wide_null(&self.format_target_name(key));
        let mut user_w = to_wide_null("yestkvm");
        let blob_size = u32::try_from(value.len())
            .map_err(|_| DiscoveryError::SecretStore("credential blob exceeds u32".into()))?;

        let cred = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: PWSTR(target_w.as_mut_ptr()),
            CredentialBlobSize: blob_size,
            CredentialBlob: value.as_ptr().cast_mut(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            UserName: PWSTR(user_w.as_mut_ptr()),
            ..Default::default()
        };

        // SAFETY: All pointers in `cred` remain valid for the synchronous `CredWriteW` call.
        unsafe { CredWriteW(&cred, 0) }
            .map_err(|e| DiscoveryError::SecretStore(format!("CredWriteW failed: {e}")))
    }

    fn load_secret(&self, key: &str) -> Result<Option<Vec<u8>>, DiscoveryError> {
        let target_w = to_wide_null(&self.format_target_name(key));
        let mut cred_ptr: *mut CREDENTIALW = std::ptr::null_mut();

        // SAFETY: `target_w` is null-terminated; returned `cred_ptr` is freed via `CredFree`.
        let res = unsafe {
            CredReadW(
                PCWSTR(target_w.as_ptr()),
                CRED_TYPE_GENERIC,
                None,
                &mut cred_ptr,
            )
        };
        if let Err(err) = res {
            // SAFETY: `GetLastError` reads thread-local Win32 error code immediately after failure.
            if unsafe { GetLastError() } == ERROR_NOT_FOUND {
                return Ok(None);
            }
            return Err(DiscoveryError::SecretStore(format!(
                "CredReadW failed: {err}"
            )));
        }

        if cred_ptr.is_null() {
            return Ok(None);
        }

        // SAFETY: `CredReadW` succeeded with a non-null `CREDENTIALW` allocated by Advapi32.
        let data = unsafe {
            let cred = &*cred_ptr;
            let len = cred.CredentialBlobSize as usize;
            let slice = if len == 0 || cred.CredentialBlob.is_null() {
                &[]
            } else {
                std::slice::from_raw_parts(cred.CredentialBlob, len)
            };
            let out = slice.to_vec();
            CredFree(cred_ptr.cast());
            out
        };

        Ok(Some(data))
    }

    fn delete_secret(&mut self, key: &str) -> Result<(), DiscoveryError> {
        let target_w = to_wide_null(&self.format_target_name(key));
        // SAFETY: `target_w` is null-terminated.
        let res = unsafe { CredDeleteW(PCWSTR(target_w.as_ptr()), CRED_TYPE_GENERIC, None) };
        if let Err(err) = res {
            // SAFETY: `GetLastError` reads thread-local Win32 error code immediately after failure.
            if unsafe { GetLastError() } == ERROR_NOT_FOUND {
                return Ok(());
            }
            return Err(DiscoveryError::SecretStore(format!(
                "CredDeleteW failed: {err}"
            )));
        }
        Ok(())
    }
}

struct ComGuard {
    should_uninit: bool,
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Only called when `CoInitializeEx` returned `S_OK` or `S_FALSE`.
            unsafe { CoUninitialize() };
        }
    }
}

/// Inspects active Windows network firewall profiles via COM `INetworkListManager`.
pub fn detect_network_profile() -> NetworkProfileStatus {
    // SAFETY: Standard COM initialization on current thread for `NetworkListManager`.
    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let should_uninit = if hr.is_ok() {
        true
    } else if hr == RPC_E_CHANGED_MODE {
        false
    } else {
        return NetworkProfileStatus::Unknown;
    };
    let _guard = ComGuard { should_uninit };

    // SAFETY: `INetworkListManager` is instantiated in-proc/local-server via `CLSCTX_ALL`.
    let manager: INetworkListManager =
        match unsafe { CoCreateInstance(&NetworkListManager, None, CLSCTX_ALL) } {
            Ok(m) => m,
            Err(_) => return NetworkProfileStatus::Unknown,
        };

    // SAFETY: Enumerates connected networks using documented COM interface.
    let networks = match unsafe { manager.GetNetworks(NLM_ENUM_NETWORK_CONNECTED) } {
        Ok(n) => n,
        Err(_) => return NetworkProfileStatus::Unknown,
    };

    let mut saw_public = false;
    let mut saw_private = false;
    let mut saw_domain = false;

    loop {
        let mut net: [Option<INetwork>; 1] = [None];
        let mut fetched = 0u32;
        // SAFETY: Single-element stack buffer passed to COM enumerator `Next`.
        let hr = unsafe { networks.Next(&mut net, Some(&mut fetched)) };
        if hr.is_err() || fetched == 0 {
            break;
        }
        if let Some(network) = net[0].take() {
            // SAFETY: Valid `INetwork` interface pointer.
            if let Ok(category) = unsafe { network.GetCategory() } {
                if category == NLM_NETWORK_CATEGORY_PRIVATE {
                    saw_private = true;
                } else if category == NLM_NETWORK_CATEGORY_DOMAIN_AUTHENTICATED {
                    saw_domain = true;
                } else if category == NLM_NETWORK_CATEGORY_PUBLIC {
                    saw_public = true;
                }
            }
        }
    }

    if saw_private {
        NetworkProfileStatus::Private
    } else if saw_domain {
        NetworkProfileStatus::Domain
    } else if saw_public {
        NetworkProfileStatus::Public
    } else {
        NetworkProfileStatus::Unknown
    }
}

/// Actionable user guidance when Windows marks the local network as `Public`.
pub const fn public_profile_guidance() -> &'static str {
    "Windows marks your active network as 'Public', which commonly blocks mDNS (UDP 5353) and LAN KVM ports. Switch the network profile to 'Private' in Windows Settings -> Network & internet -> Properties, or use manual IP fallback."
}
