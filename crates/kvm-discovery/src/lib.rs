pub mod identity;
pub mod mdns;
pub mod wake;

#[cfg(target_os = "windows")]
pub mod windows_cred;

#[cfg(target_os = "macos")]
pub mod macos_cred;

use kvm_core::PeerId;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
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
