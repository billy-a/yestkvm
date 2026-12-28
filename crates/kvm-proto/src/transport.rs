use crate::messages::{ControlMessage, FastDatagram, ProtoError};
use kvm_core::PeerId;
use thiserror::Error;

/// Transport session errors across the encrypted UDP/TCP channels.
#[derive(Debug, Error)]
pub enum TransportError {
    #[error("peer session disconnected")]
    Disconnected,
    #[error("protocol error: {0}")]
    Protocol(#[from] ProtoError),
    #[error("transport I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("encryption error: {0}")]
    Encryption(String),
    #[error("{0}")]
    Refused(String),
}

/// OS- and protocol-agnostic session contract implemented by Hybrid Raw UDP+TCP (and optionally QUIC).
pub trait TransportSession: Send + Sync {
    fn peer_id(&self) -> PeerId;

    /// Sends coalesced `(dx, dy)` mouse deltas over the unreliable fast datagram path.
    fn send_fast_datagram(&self, datagram: FastDatagram) -> Result<(), TransportError>;

    /// Sends a reliable control message respecting [`crate::ControlPriority`].
    fn send_control(&self, message: ControlMessage) -> Result<(), TransportError>;

    /// Returns the preferred mouse-coalescer flush interval tuned from live RTT/jitter.
    fn recommended_flush_interval(&self, default: std::time::Duration) -> std::time::Duration {
        default
    }
}
