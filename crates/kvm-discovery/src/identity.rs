use crate::{DiscoveryError, SecretStore};
use kvm_core::PeerId;
use kvm_proto::StaticKeypair;
use serde::{Deserialize, Serialize};

pub const IDENTITY_SECRET_KEY: &str = "identity-x25519";
pub const PINNED_PEERS_SECRET_KEY: &str = "pinned-peers";

/// Persistent local device X25519 identity backed by an encrypted OS [`SecretStore`].
#[derive(Clone, Debug)]
pub struct DeviceIdentity {
    pub keypair: StaticKeypair,
}

impl DeviceIdentity {
    /// Loads the existing identity keypair from `store`, or generates and persists a new one.
    pub fn load_or_create(store: &mut dyn SecretStore) -> Result<Self, DiscoveryError> {
        if let Some(raw) = store.load_secret(IDENTITY_SECRET_KEY)?
            && raw.len() == 64
        {
            let private: [u8; 32] = raw[0..32]
                .try_into()
                .map_err(|_| DiscoveryError::SecretStore("corrupt private key".into()))?;
            let public: [u8; 32] = raw[32..64]
                .try_into()
                .map_err(|_| DiscoveryError::SecretStore("corrupt public key".into()))?;
            return Ok(Self {
                keypair: StaticKeypair { private, public },
            });
        }

        let keypair = StaticKeypair::generate()
            .map_err(|e| DiscoveryError::SecretStore(format!("keygen failed: {e}")))?;
        let mut blob = Vec::with_capacity(64);
        blob.extend_from_slice(&keypair.private);
        blob.extend_from_slice(&keypair.public);
        store.store_secret(IDENTITY_SECRET_KEY, &blob)?;
        Ok(Self { keypair })
    }

    pub const fn peer_id(&self) -> PeerId {
        self.keypair.peer_id()
    }
}

/// Trusted remote peer approved via 6-digit TOFU verification.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PinnedPeer {
    pub peer_id: PeerId,
    pub display_name: String,
}

/// Helper managing pinned peers inside [`SecretStore`] without plaintext config files.
pub struct PinnedPeerStore;

impl PinnedPeerStore {
    pub fn load_all(store: &dyn SecretStore) -> Result<Vec<PinnedPeer>, DiscoveryError> {
        let Some(bytes) = store.load_secret(PINNED_PEERS_SECRET_KEY)? else {
            return Ok(Vec::new());
        };
        serde_json::from_slice(&bytes)
            .map_err(|e| DiscoveryError::SecretStore(format!("decode pinned peers: {e}")))
    }

    pub fn pin_peer(store: &mut dyn SecretStore, peer: PinnedPeer) -> Result<(), DiscoveryError> {
        let mut list = Self::load_all(store)?;
        list.retain(|existing| existing.peer_id != peer.peer_id);
        list.push(peer);
        let bytes = serde_json::to_vec(&list)
            .map_err(|e| DiscoveryError::SecretStore(format!("encode pinned peers: {e}")))?;
        store.store_secret(PINNED_PEERS_SECRET_KEY, &bytes)
    }

    pub fn remove_peer(
        store: &mut dyn SecretStore,
        peer_id: &PeerId,
    ) -> Result<bool, DiscoveryError> {
        let mut list = Self::load_all(store)?;
        let before = list.len();
        list.retain(|existing| existing.peer_id != *peer_id);
        if list.len() == before {
            return Ok(false);
        }
        let bytes = serde_json::to_vec(&list)
            .map_err(|e| DiscoveryError::SecretStore(format!("encode pinned peers: {e}")))?;
        store.store_secret(PINNED_PEERS_SECRET_KEY, &bytes)?;
        Ok(true)
    }

    pub fn is_pinned(store: &dyn SecretStore, peer_id: &PeerId) -> Result<bool, DiscoveryError> {
        Ok(Self::load_all(store)?.iter().any(|p| p.peer_id == *peer_id))
    }
}
