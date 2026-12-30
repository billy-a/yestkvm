pub mod crypto;
pub mod hybrid;
pub mod icon_cache;
pub mod messages;
pub mod pairing;
pub mod transport;

pub use crypto::{ENCRYPTED_DATAGRAM_LEN, StaticKeypair, UdpCipher};
pub use hybrid::{
    CoalescerPump, HybridConfig, HybridListener, HybridSession, PeerAuthPolicy, SessionEvent,
    SessionMetricsSnapshot, VideoStreamBroker,
};
pub use icon_cache::IconCache;
pub use messages::{
    ControlMessage, ControlPriority, FastDatagram, FocusOutcome, HANDSHAKE_MODE_IK_PINNED,
    HANDSHAKE_MODE_VIDEO_STREAM, HANDSHAKE_MODE_XX_PAIRING, LinkAnswer, LinkStep,
    NOISE_PATTERN_PAIRING, NOISE_PATTERN_SESSION, PROTOCOL_VERSION, ProtoError, ReplayGuard,
};
pub use pairing::{Decision, PairingCode, PairingPolicy};
pub use transport::{TransportError, TransportSession};

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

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
    fn udp_cipher_authenticates_and_ignores_spoofed_seq() {
        let hash = [0xAAu8; 32];
        let secret = [0x55u8; 32];
        let (tx, initiator_rx) = UdpCipher::derive_directional_pair(&hash, &secret, true);
        let (_, rx) = UdpCipher::derive_directional_pair(&hash, &secret, false);
        let mut replay = ReplayGuard::new();

        let pkt1 = tx
            .encrypt(FastDatagram {
                seq: 1,
                dx: 10,
                dy: -5,
            })
            .unwrap();
        // Initiator's own rx key (`r2i`) must not decrypt `i2r` packets (directional separation).
        assert!(
            initiator_rx
                .decrypt_verified(&pkt1, &mut ReplayGuard::new())
                .is_err()
        );
        assert_eq!(
            rx.decrypt_verified(&pkt1, &mut replay).unwrap(),
            Some(FastDatagram {
                seq: 1,
                dx: 10,
                dy: -5
            })
        );

        // Forge packet with huge seq=999_999 and tampered ciphertext/tag: must fail AND NOT advance replay guard!
        let mut forged = tx
            .encrypt(FastDatagram {
                seq: 999_999,
                dx: 1,
                dy: 1,
            })
            .unwrap();
        forged[12] ^= 0xFF;
        assert!(rx.decrypt_verified(&forged, &mut replay).is_err());

        // Legitimate packet seq=2 must still be accepted!
        let pkt2 = tx
            .encrypt(FastDatagram {
                seq: 2,
                dx: 4,
                dy: 7,
            })
            .unwrap();
        assert_eq!(
            rx.decrypt_verified(&pkt2, &mut replay).unwrap(),
            Some(FastDatagram {
                seq: 2,
                dx: 4,
                dy: 7
            })
        );
        // Replay of pkt1 must drop cleanly as Ok(None)
        assert_eq!(rx.decrypt_verified(&pkt1, &mut replay).unwrap(), None);
    }

    #[test]
    fn coalescer_pump_flushes_pending_deltas() {
        struct RecordingTransport(Mutex<Vec<FastDatagram>>);
        impl TransportSession for RecordingTransport {
            fn peer_id(&self) -> kvm_core::PeerId {
                kvm_core::PeerId::from_bytes([1u8; 32])
            }
            fn send_fast_datagram(&self, dgram: FastDatagram) -> Result<(), TransportError> {
                self.0.lock().unwrap().push(dgram);
                Ok(())
            }
            fn send_control(&self, _msg: ControlMessage) -> Result<(), TransportError> {
                Ok(())
            }
        }

        let coalescer = Arc::new(kvm_core::LockFreeDeltaCoalescer::new());
        let transport = Arc::new(RecordingTransport(Mutex::new(Vec::new())));
        let pump = CoalescerPump::new(Arc::clone(&coalescer), transport.clone());

        assert!(!pump.flush_now().unwrap());
        coalescer.push_delta(6, -2);
        coalescer.push_delta(4, 5);
        assert!(pump.flush_now().unwrap());
        assert!(!pump.flush_now().unwrap());

        let sent = transport.0.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0],
            FastDatagram {
                seq: 1,
                dx: 10,
                dy: 3
            }
        );
    }

    /// The pump and the session both send movement, and the other PC drops what is older than
    /// the last it got.
    #[test]
    fn movement_sent_from_two_threads_all_counts() {
        #[derive(Default)]
        struct OtherPc(Mutex<(ReplayGuard, i32, i32)>);
        impl TransportSession for OtherPc {
            fn peer_id(&self) -> kvm_core::PeerId {
                kvm_core::PeerId::from_bytes([1u8; 32])
            }
            fn send_fast_datagram(&self, sent: FastDatagram) -> Result<(), TransportError> {
                let mut other = self.0.lock().unwrap();
                if other.0.accept(sent.seq) {
                    other.1 += sent.dx;
                    other.2 += sent.dy;
                }
                Ok(())
            }
            fn send_control(&self, _: ControlMessage) -> Result<(), TransportError> {
                Ok(())
            }
        }

        const MOVES: i32 = 100_000;
        let coalescer = Arc::new(kvm_core::LockFreeDeltaCoalescer::new());
        let other_pc = Arc::new(OtherPc::default());
        let pump = CoalescerPump::new(Arc::clone(&coalescer), other_pc.clone());
        let moving = std::sync::atomic::AtomicBool::new(true);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    while moving.load(std::sync::atomic::Ordering::Relaxed) {
                        pump.flush_now().unwrap();
                    }
                });
            }
            for _ in 0..MOVES {
                coalescer.push_delta(-1, 2);
            }
            moving.store(false, std::sync::atomic::Ordering::Relaxed);
        });
        pump.flush_now().unwrap();
        let other = other_pc.0.lock().unwrap();
        assert_eq!((other.1, other.2), (-MOVES, 2 * MOVES));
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
