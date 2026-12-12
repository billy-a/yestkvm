pub mod icon_cache;
pub mod messages;
pub mod transport;

pub use icon_cache::IconCache;
pub use messages::{
    ControlMessage, ControlPriority, FastDatagram, FocusOutcome, NOISE_PATTERN_PAIRING,
    NOISE_PATTERN_SESSION, ProtoError, ReplayGuard,
};
pub use transport::{TransportError, TransportSession};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_datagram_roundtrip_preserves_signed_deltas() {
        let pkt = FastDatagram {
            seq: 42_000_123,
            dx: -128,
            dy: 512,
        };
        let raw = pkt.encode();
        let decoded = FastDatagram::decode(&raw).expect("valid 16-byte datagram");
        assert_eq!(decoded, pkt);
    }

    #[test]
    fn fast_datagram_rejects_wrong_length() {
        let err = FastDatagram::decode(&[0u8; 8]).unwrap_err();
        assert_eq!(
            err,
            ProtoError::InvalidDatagramLength {
                expected: FastDatagram::WIRE_LEN,
                actual: 8,
            }
        );
    }

    #[test]
    fn replay_guard_drops_out_of_order_and_duplicates() {
        let mut guard = ReplayGuard::new();
        assert!(guard.accept(1));
        assert!(guard.accept(5));
        assert!(!guard.accept(5));
        assert!(!guard.accept(3));
        assert!(guard.accept(6));
    }

    #[test]
    fn icon_cache_deduplicates_and_evicts_bounded() {
        let mut cache = IconCache::new(2);
        let h1 = cache.insert_and_hash(vec![1, 2, 3, 4]);
        let h1_dup = cache.insert_and_hash(vec![1, 2, 3, 4]);
        assert_eq!(h1, h1_dup);
        assert_eq!(cache.len(), 1);

        let h2 = cache.insert_and_hash(vec![5, 6, 7, 8]);
        let h3 = cache.insert_and_hash(vec![9, 10, 11, 12]);
        assert_eq!(cache.len(), 2);
        assert!(!cache.contains(&h1));
        assert!(cache.contains(&h2));
        assert!(cache.contains(&h3));
    }

    #[test]
    fn focus_request_outranks_bulk_transfers() {
        let focus = ControlMessage::FocusWindowReq {
            window_id: kvm_core::WindowId(7),
            warp_cursor: true,
        };
        let icon = ControlMessage::IconChunk {
            hash: [1u8; 32],
            offset: 0,
            total_len: 1024,
            data: vec![0u8; 64],
        };
        assert_eq!(focus.priority(), ControlPriority::Critical);
        assert_eq!(icon.priority(), ControlPriority::Bulk);
        assert!(focus.priority() < icon.priority());
    }
}
