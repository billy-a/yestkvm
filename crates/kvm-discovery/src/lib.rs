pub mod identity;
pub mod mdns;

#[cfg(target_os = "windows")]
pub mod windows_cred;

#[cfg(target_os = "macos")]
pub mod macos_cred;

use kvm_core::PeerId;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt;
use std::net::SocketAddr;
use thiserror::Error;

pub use identity::{
    DeviceIdentity, IDENTITY_SECRET_KEY, PINNED_PEERS_SECRET_KEY, PinnedPeer, PinnedPeerStore,
};
pub use mdns::{MdnsPeerDiscovery, parse_peer_id_hex};

/// DNS-SD service type advertised over mDNS (IPv4 224.0.0.251 & IPv6 ff02::fb, UDP 5353).
pub const MDNS_SERVICE_TYPE: &str = "_yestkvm._tcp.local.";

/// Active Windows/OS network firewall profile classification.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum NetworkProfileStatus {
    Private,
    Public,
    Domain,
    Unknown,
}

/// Detects the active OS network profile (`Public` vs `Private` on Windows).
pub fn current_network_profile() -> NetworkProfileStatus {
    #[cfg(target_os = "windows")]
    {
        windows_cred::detect_network_profile()
    }
    #[cfg(not(target_os = "windows"))]
    {
        NetworkProfileStatus::Unknown
    }
}

/// Discovered or manually configured peer endpoint on the local network.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PeerEndpoint {
    pub peer_id: PeerId,
    pub display_name: String,
    pub addrs: Vec<SocketAddr>,
    pub control_port: u16,
    pub datagram_port: u16,
    pub discovered_via_mdns: bool,
}

/// Asynchronous peer discovery updates pushed over a runtime-agnostic `flume` channel.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DiscoveryEvent {
    PeerFound(PeerEndpoint),
    PeerRemoved(PeerId),
    NetworkProfileChanged(NetworkProfileStatus),
}

/// Deterministic 6-digit Trust-On-First-Use verification code displayed on both peers.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct TofuVerificationCode(u32);

impl TofuVerificationCode {
    /// Derives a symmetric 6-digit SAS code from both peers' static public keys.
    ///
    /// Keys are sorted lexicographically prior to hashing so both initiator and responder
    /// compute the exact same code.
    pub fn derive(local_pubkey: &[u8; 32], remote_pubkey: &[u8; 32]) -> Self {
        let (first, second) = if local_pubkey <= remote_pubkey {
            (local_pubkey, remote_pubkey)
        } else {
            (remote_pubkey, local_pubkey)
        };
        let mut hasher = Sha256::new();
        hasher.update(b"yestkvm-tofu-v1");
        hasher.update(first);
        hasher.update(second);
        let digest: [u8; 32] = hasher.finalize().into();
        let raw = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
        Self(raw % 1_000_000)
    }

    pub const fn as_u32(self) -> u32 {
        self.0
    }
}

impl fmt::Display for TofuVerificationCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:03}-{:03}", self.0 / 1000, self.0 % 1000)
    }
}

#[derive(Debug, Error)]
pub enum DiscoveryError {
    #[error("discovery service error: {0}")]
    Backend(String),
    #[error("credential store error: {0}")]
    SecretStore(String),
}

/// Contract for automatic mDNS discovery and manual IP/hostname fallback.
pub trait PeerDiscovery: Send + Sync {
    fn start(
        &mut self,
        local_name: &str,
        control_port: u16,
        datagram_port: u16,
    ) -> Result<flume::Receiver<DiscoveryEvent>, DiscoveryError>;

    fn add_manual_endpoint(&mut self, host_or_ip: &str, port: u16) -> Result<(), DiscoveryError>;

    fn stop(&mut self) -> Result<(), DiscoveryError>;
}

/// OS-encrypted credential storage contract for identity keys and pinned peer public keys.
///
/// Secrets must never be stored in plaintext JSON configuration files.
pub trait SecretStore: Send + Sync {
    fn store_secret(&mut self, key: &str, value: &[u8]) -> Result<(), DiscoveryError>;
    fn load_secret(&self, key: &str) -> Result<Option<Vec<u8>>, DiscoveryError>;
    fn delete_secret(&mut self, key: &str) -> Result<(), DiscoveryError>;
}

/// In-memory [`SecretStore`] used exclusively for deterministic unit and CI tests.
#[derive(Debug, Default)]
pub struct InMemorySecretStore {
    map: HashMap<String, Vec<u8>>,
}

impl InMemorySecretStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SecretStore for InMemorySecretStore {
    fn store_secret(&mut self, key: &str, value: &[u8]) -> Result<(), DiscoveryError> {
        self.map.insert(key.to_string(), value.to_vec());
        Ok(())
    }

    fn load_secret(&self, key: &str) -> Result<Option<Vec<u8>>, DiscoveryError> {
        Ok(self.map.get(key).cloned())
    }

    fn delete_secret(&mut self, key: &str) -> Result<(), DiscoveryError> {
        self.map.remove(key);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tofu_code_is_symmetric_regardless_of_initiator() {
        let a = [0x11u8; 32];
        let b = [0x42u8; 32];
        let code_ab = TofuVerificationCode::derive(&a, &b);
        let code_ba = TofuVerificationCode::derive(&b, &a);
        assert_eq!(code_ab, code_ba);
        assert_eq!(code_ab.to_string().len(), 7);
    }

    #[test]
    fn in_memory_secret_store_roundtrips_and_deletes() {
        let mut store = InMemorySecretStore::new();
        assert_eq!(store.load_secret("identity").unwrap(), None);
        store.store_secret("identity", b"secret-key-bytes").unwrap();
        assert_eq!(
            store.load_secret("identity").unwrap(),
            Some(b"secret-key-bytes".to_vec())
        );
        store.delete_secret("identity").unwrap();
        assert_eq!(store.load_secret("identity").unwrap(), None);
    }

    #[test]
    fn device_identity_persists_and_reloads_across_calls() {
        let mut store = InMemorySecretStore::new();
        let first = DeviceIdentity::load_or_create(&mut store).unwrap();
        let second = DeviceIdentity::load_or_create(&mut store).unwrap();
        assert_eq!(first.peer_id(), second.peer_id());
        assert_eq!(first.keypair.private, second.keypair.private);
    }

    #[test]
    fn pinned_peer_store_pins_lists_and_removes() {
        let mut store = InMemorySecretStore::new();
        let peer_id = PeerId::from_bytes([0xABu8; 32]);
        assert!(!PinnedPeerStore::is_pinned(&store, &peer_id).unwrap());

        PinnedPeerStore::pin_peer(
            &mut store,
            PinnedPeer {
                peer_id,
                display_name: "Laptop".into(),
            },
        )
        .unwrap();
        assert!(PinnedPeerStore::is_pinned(&store, &peer_id).unwrap());

        let parsed = parse_peer_id_hex(&peer_id.to_string()).unwrap();
        assert_eq!(parsed, peer_id);

        assert!(PinnedPeerStore::remove_peer(&mut store, &peer_id).unwrap());
        assert!(!PinnedPeerStore::is_pinned(&store, &peer_id).unwrap());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_credential_store_formats_target_prefix() {
        let store = windows_cred::WindowsCredentialStore::new();
        assert_eq!(
            store.format_target_name("identity-x25519"),
            "yestkvm:identity-x25519"
        );
    }
}
