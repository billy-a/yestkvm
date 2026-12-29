use kvm_core::{ModifierKey, NetworkQuality, PeerId};
use kvm_daemon::SessionCoordinator;
use kvm_discovery::{DeviceIdentity, InMemorySecretStore, PinnedPeer, PinnedPeerStore};
use kvm_input_capture::logic::{VK_LCONTROL, VK_LMENU};
use kvm_input_capture::mock::MockInputCapture;
use kvm_input_capture::{CaptureConfig, CaptureError, CapturedInputEvent, InputCapture};
use kvm_input_emulation::mock::MockInputEmulation;
use kvm_input_emulation::{EmulatedInputEvent, InputEmulation};
use kvm_proto::{
    ControlMessage, Decision, FastDatagram, HybridConfig, HybridListener, HybridSession,
    PeerAuthPolicy, SessionEvent, TransportSession,
};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::UdpSocket;

fn loopback_addr(port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
}

#[tokio::test]
async fn tofu_pairing_handshake_computes_matching_6_digit_code_and_pins_peers() {
    let mut store_a = InMemorySecretStore::new();
    let mut store_b = InMemorySecretStore::new();
    let id_a = DeviceIdentity::load_or_create(&mut store_a).unwrap();
    let id_b = DeviceIdentity::load_or_create(&mut store_b).unwrap();

    let code_a = Arc::new(Mutex::new(None));
    let code_b = Arc::new(Mutex::new(None));

    let listener = HybridListener::bind(
        loopback_addr(0),
        loopback_addr(0),
        id_b.keypair.clone(),
        "PC-B",
        HybridConfig::default(),
    )
    .await
    .unwrap();
    let addr = listener.local_tcp_addr().unwrap();

    let code_b_clone = Arc::clone(&code_b);
    let accept_task = tokio::spawn(async move {
        listener
            .accept(PeerAuthPolicy::TofuPairing(Arc::new(move |_, code| {
                *code_b_clone.lock().unwrap() = code;
                Decision::Allow
            })))
            .await
            .unwrap()
    });

    let code_a_clone = Arc::clone(&code_a);
    let session_a = HybridSession::connect_pairing(
        addr,
        loopback_addr(0),
        &id_a.keypair,
        "PC-A",
        PeerAuthPolicy::TofuPairing(Arc::new(move |_, code| {
            *code_a_clone.lock().unwrap() = code;
            Decision::Allow
        })),
        HybridConfig::default(),
    )
    .await
    .unwrap();

    let session_b = accept_task.await.unwrap();
    assert_eq!(session_a.peer_id(), id_b.peer_id());
    assert_eq!(session_b.peer_id(), id_a.peer_id());
    assert_eq!(*code_a.lock().unwrap(), *code_b.lock().unwrap());
    assert!(code_a.lock().unwrap().is_some());

    PinnedPeerStore::pin_peer(
        &mut store_a,
        PinnedPeer {
            peer_id: session_a.peer_id(),
            display_name: session_a.peer_name().to_string(),
        },
    )
    .unwrap();
    assert!(PinnedPeerStore::is_pinned(&store_a, &id_b.peer_id()).unwrap());
}

/// Versions before 1.0 took the code from the two keys, which anyone on the network could match.
/// They still connect to a PC they are paired with, but can't pair any more.
#[tokio::test]
async fn an_older_version_gets_no_code() {
    use kvm_proto::crypto::{read_handshake_frame, write_handshake_frame};
    use tokio::io::AsyncWriteExt;

    let id = DeviceIdentity::load_or_create(&mut InMemorySecretStore::new()).unwrap();
    let old = DeviceIdentity::load_or_create(&mut InMemorySecretStore::new()).unwrap();
    let listener = HybridListener::bind(
        loopback_addr(0),
        loopback_addr(0),
        id.keypair,
        "New",
        HybridConfig::default(),
    )
    .await
    .unwrap();
    let addr = listener.local_tcp_addr().unwrap();
    let (code_tx, code_rx) = flume::unbounded();
    let accepting = tokio::spawn(async move {
        let policy = PeerAuthPolicy::TofuPairing(Arc::new(move |_, code| {
            code_tx.send(code).unwrap();
            Decision::Refuse("too old")
        }));
        listener.accept(policy).await.map(|_| ())
    });

    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let preamble = [
        kvm_proto::PROTOCOL_VERSION,
        kvm_proto::HANDSHAKE_MODE_XX_PAIRING,
    ];
    stream.write_all(&preamble).await.unwrap();
    let mut noise = snow::Builder::new(kvm_proto::NOISE_PATTERN_PAIRING.parse().unwrap())
        .local_private_key(&old.keypair.private)
        .unwrap()
        .build_initiator()
        .unwrap();
    let mut buf = vec![0u8; 1024];
    let len = noise.write_message(&[], &mut buf).unwrap();
    write_handshake_frame(&mut stream, &buf[..len])
        .await
        .unwrap();
    let answer = read_handshake_frame(&mut stream).await.unwrap();
    let extra = noise.read_message(&answer, &mut buf).unwrap();
    assert_eq!(extra, 0, "nothing an older version doesn't know");
    let len = noise.write_message(&[], &mut buf).unwrap();
    write_handshake_frame(&mut stream, &buf[..len])
        .await
        .unwrap();

    let refused = accepting.await.unwrap().unwrap_err();
    assert_eq!(refused.to_string(), "too old");
    assert_eq!(code_rx.recv().unwrap(), None);
}

/// Whoever connects knows the code first, and could leave and try again until it fits.
#[tokio::test]
async fn trying_out_codes_is_slow() {
    use kvm_proto::crypto::{read_handshake_frame, write_handshake_frame};
    use tokio::io::AsyncWriteExt;

    let id = DeviceIdentity::load_or_create(&mut InMemorySecretStore::new()).unwrap();
    let guesser = DeviceIdentity::load_or_create(&mut InMemorySecretStore::new()).unwrap();
    let listener = HybridListener::bind(
        loopback_addr(0),
        loopback_addr(0),
        id.keypair,
        "Target",
        HybridConfig::default(),
    )
    .await
    .unwrap();
    let addr = listener.local_tcp_addr().unwrap();
    let listener = Arc::new(listener);
    tokio::spawn(async move {
        loop {
            let (stream, from) = listener.accept_socket().await.unwrap();
            let listener = Arc::clone(&listener);
            tokio::spawn(async move {
                let ask = PeerAuthPolicy::TofuPairing(Arc::new(|_, _| Decision::Refuse("no")));
                let _ = listener.answer(stream, from, ask).await;
            });
        }
    });

    let start = std::time::Instant::now();
    let guesses = (0..3).map(|_| async {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let preamble = [
            kvm_proto::PROTOCOL_VERSION,
            kvm_proto::HANDSHAKE_MODE_XX_PAIRING,
        ];
        stream.write_all(&preamble).await.unwrap();
        let mut noise = snow::Builder::new(kvm_proto::NOISE_PATTERN_PAIRING.parse().unwrap())
            .local_private_key(&guesser.keypair.private)
            .unwrap()
            .build_initiator()
            .unwrap();
        let mut buf = vec![0u8; 1024];
        let len = noise.write_message(&[7; 32], &mut buf).unwrap();
        write_handshake_frame(&mut stream, &buf[..len])
            .await
            .unwrap();
        let answer = read_handshake_frame(&mut stream).await.unwrap();
        assert_eq!(noise.read_message(&answer, &mut buf).unwrap(), 32);
    });
    // At the same time, so that more connections don't help either.
    let mut guesses = guesses.collect::<Vec<_>>().into_iter();
    let (a, b, c) = (
        guesses.next().unwrap(),
        guesses.next().unwrap(),
        guesses.next().unwrap(),
    );
    tokio::join!(a, b, c);
    assert!(start.elapsed() >= Duration::from_secs(2));
}

#[tokio::test]
async fn pinned_ik_reconnect_succeeds_and_rejects_untrusted_peer() {
    let mut store_a = InMemorySecretStore::new();
    let mut store_b = InMemorySecretStore::new();
    let mut store_evil = InMemorySecretStore::new();
    let id_a = DeviceIdentity::load_or_create(&mut store_a).unwrap();
    let id_b = DeviceIdentity::load_or_create(&mut store_b).unwrap();
    let id_evil = DeviceIdentity::load_or_create(&mut store_evil).unwrap();

    PinnedPeerStore::pin_peer(
        &mut store_b,
        PinnedPeer {
            peer_id: id_a.peer_id(),
            display_name: "Trusted-A".into(),
        },
    )
    .unwrap();
    let store_b = Arc::new(store_b);

    let listener = HybridListener::bind(
        loopback_addr(0),
        loopback_addr(0),
        id_b.keypair.clone(),
        "PC-B",
        HybridConfig::default(),
    )
    .await
    .unwrap();
    let addr = listener.local_tcp_addr().unwrap();

    let store_b_ref = Arc::clone(&store_b);
    let policy = PeerAuthPolicy::PinnedOnly(Arc::new(move |peer_id| {
        PinnedPeerStore::is_pinned(store_b_ref.as_ref(), peer_id).unwrap_or(false)
    }));

    // 1. Trusted peer A connects via 1-RTT Noise_IK
    let policy_ok = policy.clone();
    let accept_ok = tokio::spawn(async move { listener.accept(policy_ok).await });
    let sess_a = HybridSession::connect_pinned(
        addr,
        loopback_addr(0),
        &id_a.keypair,
        &id_b.keypair.public,
        "Trusted-A",
        HybridConfig::default(),
    )
    .await
    .unwrap();
    let sess_b = accept_ok.await.unwrap().unwrap();
    assert_eq!(sess_b.peer_id(), id_a.peer_id());
    sess_a.close();
    sess_b.close();

    // 2. Untrusted peer must be rejected by PinnedOnly listener
    let listener2 = HybridListener::bind(
        loopback_addr(0),
        loopback_addr(0),
        id_b.keypair.clone(),
        "PC-B",
        HybridConfig::default(),
    )
    .await
    .unwrap();
    let addr2 = listener2.local_tcp_addr().unwrap();
    let accept_reject = tokio::spawn(async move { listener2.accept(policy).await });

    let evil_res = HybridSession::connect_pinned(
        addr2,
        loopback_addr(0),
        &id_evil.keypair,
        &id_b.keypair.public,
        "Untrusted-C",
        HybridConfig::default(),
    )
    .await;
    assert!(evil_res.is_err());
    assert!(accept_reject.await.unwrap().is_err());
}

#[tokio::test]
async fn coalesced_8000hz_mouse_burst_preserves_exact_delta_sum_over_encrypted_udp() {
    let mut store_a = InMemorySecretStore::new();
    let mut store_b = InMemorySecretStore::new();
    let id_a = DeviceIdentity::load_or_create(&mut store_a).unwrap();
    let id_b = DeviceIdentity::load_or_create(&mut store_b).unwrap();

    let listener = HybridListener::bind(
        loopback_addr(0),
        loopback_addr(0),
        id_b.keypair.clone(),
        "Target",
        HybridConfig::default(),
    )
    .await
    .unwrap();
    let addr = listener.local_tcp_addr().unwrap();

    let allow_all = PeerAuthPolicy::TofuPairing(Arc::new(|_, _| Decision::Allow));
    let allow_all_srv = allow_all.clone();
    let accept_task = tokio::spawn(async move { listener.accept(allow_all_srv).await.unwrap() });
    let sess_host = Arc::new(
        HybridSession::connect_pairing(
            addr,
            loopback_addr(0),
            &id_a.keypair,
            "Host",
            allow_all,
            HybridConfig::default(),
        )
        .await
        .unwrap(),
    );
    let sess_target = Arc::new(accept_task.await.unwrap());

    let mut host_cap = MockInputCapture::new();
    let coalescer_handle = Arc::new(kvm_core::LockFreeDeltaCoalescer::new());
    let _unused_rx = host_cap
        .start(CaptureConfig::default(), Arc::clone(&coalescer_handle))
        .unwrap();

    // Wire host coordinator with its own MockInputCapture + MockInputEmulation
    let host_coord = SessionCoordinator::start(
        Arc::clone(&sess_host),
        Box::new(MockInputCapture::new()),
        Box::new(MockInputEmulation::new()),
        NetworkQuality::WifiGood, // 500 Hz (2 ms)
        true,
    )
    .unwrap();

    let received_events = Arc::new(Mutex::new(Vec::<EmulatedInputEvent>::new()));
    struct SharedEmu(Arc<Mutex<Vec<EmulatedInputEvent>>>);
    impl InputEmulation for SharedEmu {
        fn emit(
            &mut self,
            event: EmulatedInputEvent,
        ) -> Result<(), kvm_input_emulation::EmulationError> {
            self.0.lock().unwrap().push(event);
            Ok(())
        }
        fn release_modifiers(
            &mut self,
            _held: &[ModifierKey],
        ) -> Result<(), kvm_input_emulation::EmulationError> {
            Ok(())
        }
    }

    let mut target_coord = SessionCoordinator::start(
        Arc::clone(&sess_target),
        Box::new(MockInputCapture::new()),
        Box::new(SharedEmu(Arc::clone(&received_events))),
        NetworkQuality::WifiGood,
        false,
    )
    .unwrap();

    let target_task = tokio::spawn(async move {
        let _ = tokio::time::timeout(Duration::from_millis(1000), async {
            loop {
                if let Ok(Some(_)) = target_coord.step().await {
                    break;
                }
            }
        })
        .await;
    });

    sess_host
        .send_control(ControlMessage::ScreenEdgeEnter { x: 0, y: 0 })
        .unwrap();

    // Simulate 160 raw 8000Hz reports over ~20ms (8 reports per ms).
    let mut expected_dx = 0i32;
    let mut expected_dy = 0i32;
    for i in 0..160 {
        let dx = if i % 3 == 0 { 2 } else { 1 };
        let dy = if i % 2 == 0 { -1 } else { 2 };
        expected_dx += dx;
        expected_dy += dy;
        host_coord.coalescer().push_delta(dx, dy);
        if i % 8 == 7 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
    // Give final adaptive tick + UDP delivery time to flush & land
    tokio::time::sleep(Duration::from_millis(40)).await;
    sess_host.close();
    sess_target.close();
    let _ = target_task.await;

    let recorded = received_events.lock().unwrap();
    let mut actual_dx = 0i32;
    let mut actual_dy = 0i32;
    let mut udp_packet_count = 0usize;
    for ev in recorded.iter() {
        if let EmulatedInputEvent::MouseMoveDelta { dx, dy } = *ev {
            actual_dx += dx;
            actual_dy += dy;
            udp_packet_count += 1;
        }
    }

    assert!(
        (1..=20).contains(&udp_packet_count),
        "expected >= 87.5% packet coalescing reduction (<=20 packets from 160 reports), got {udp_packet_count}"
    );
    assert_eq!((actual_dx, actual_dy), (expected_dx, expected_dy));
}

#[tokio::test]
async fn spoofed_and_out_of_order_udp_packets_do_not_corrupt_replay_guard() {
    let mut store_a = InMemorySecretStore::new();
    let mut store_b = InMemorySecretStore::new();
    let id_a = DeviceIdentity::load_or_create(&mut store_a).unwrap();
    let id_b = DeviceIdentity::load_or_create(&mut store_b).unwrap();

    let listener = HybridListener::bind(
        loopback_addr(0),
        loopback_addr(0),
        id_b.keypair.clone(),
        "Target",
        HybridConfig::default(),
    )
    .await
    .unwrap();
    let addr = listener.local_tcp_addr().unwrap();

    let allow = PeerAuthPolicy::TofuPairing(Arc::new(|_, _| Decision::Allow));
    let allow_srv = allow.clone();
    let accept_task = tokio::spawn(async move { listener.accept(allow_srv).await.unwrap() });
    let sess_a = HybridSession::connect_pairing(
        addr,
        loopback_addr(0),
        &id_a.keypair,
        "Host",
        allow,
        HybridConfig::default(),
    )
    .await
    .unwrap();
    let sess_b = accept_task.await.unwrap();

    // Legit seq=1
    sess_a
        .send_fast_datagram(FastDatagram {
            seq: 1,
            dx: 5,
            dy: 6,
        })
        .unwrap();

    // Spoof packet directly to B's UDP port claiming seq=999_999 with bogus Poly1305 tag
    let attacker = UdpSocket::bind(loopback_addr(0)).await.unwrap();
    let mut bogus = [0u8; 40];
    bogus[0..8].copy_from_slice(&999_999u64.to_be_bytes());
    attacker
        .send_to(&bogus, sess_b.local_udp_addr().unwrap())
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(15)).await;

    // Out-of-order replay seq=1 (must drop), followed by legitimate seq=2 (must succeed!)
    sess_a
        .send_fast_datagram(FastDatagram {
            seq: 1,
            dx: 99,
            dy: 99,
        })
        .unwrap();
    sess_a
        .send_fast_datagram(FastDatagram {
            seq: 2,
            dx: 7,
            dy: 8,
        })
        .unwrap();

    let mut received = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
    while tokio::time::Instant::now() < deadline && received.len() < 2 {
        if let Ok(SessionEvent::FastDelta(d)) =
            tokio::time::timeout(Duration::from_millis(50), sess_b.events().recv_async())
                .await
                .unwrap_or(Err(flume::RecvError::Disconnected))
        {
            received.push(d);
        }
    }

    assert_eq!(
        received,
        vec![
            FastDatagram {
                seq: 1,
                dx: 5,
                dy: 6
            },
            FastDatagram {
                seq: 2,
                dx: 7,
                dy: 8
            },
        ]
    );
}

#[tokio::test]
async fn critical_control_messages_preempt_bulk_chunks_and_clicks_flush_coalescer() {
    let mut store_a = InMemorySecretStore::new();
    let mut store_b = InMemorySecretStore::new();
    let id_a = DeviceIdentity::load_or_create(&mut store_a).unwrap();
    let id_b = DeviceIdentity::load_or_create(&mut store_b).unwrap();

    let listener = HybridListener::bind(
        loopback_addr(0),
        loopback_addr(0),
        id_b.keypair.clone(),
        "Target",
        HybridConfig::default(),
    )
    .await
    .unwrap();
    let addr = listener.local_tcp_addr().unwrap();

    let allow = PeerAuthPolicy::TofuPairing(Arc::new(|_, _| Decision::Allow));
    let allow_srv = allow.clone();
    let accept_task = tokio::spawn(async move { listener.accept(allow_srv).await.unwrap() });
    let sess_a = HybridSession::connect_pairing(
        addr,
        loopback_addr(0),
        &id_a.keypair,
        "Host",
        allow,
        HybridConfig::default(),
    )
    .await
    .unwrap();
    let sess_b = accept_task.await.unwrap();

    // Enqueue 10 bulk icon chunks first, then 1 critical FocusWindowReq
    for i in 0..10u32 {
        sess_a
            .send_control(ControlMessage::IconChunk {
                hash: [9u8; 32],
                offset: i * 1024,
                total_len: 10 * 1024,
                data: vec![0xAB; 1024],
            })
            .unwrap();
    }
    sess_a
        .send_control(ControlMessage::FocusWindowReq {
            window_id: kvm_core::WindowId(42),
            warp_cursor: true,
        })
        .unwrap();

    let mut order = Vec::new();
    for _ in 0..11 {
        if let Ok(SessionEvent::Control(msg)) =
            tokio::time::timeout(Duration::from_millis(500), sess_b.events().recv_async())
                .await
                .unwrap()
        {
            order.push(msg);
        }
    }

    let focus_pos = order
        .iter()
        .position(|m| matches!(m, ControlMessage::FocusWindowReq { .. }))
        .expect("FocusWindowReq arrived");
    assert!(
        focus_pos < 10,
        "Critical FocusWindowReq should preempt queued Bulk chunks (arrived at index {focus_pos})"
    );

    // Part B: Discrete MouseButton event triggers instant zero-wait flush of pending coalesced deltas
    let (cap_tx, cap_rx) = flume::unbounded();
    struct ChannelCapture(Option<flume::Receiver<CapturedInputEvent>>);
    impl InputCapture for ChannelCapture {
        fn start(
            &mut self,
            _config: CaptureConfig,
            _coalescer: Arc<kvm_core::LockFreeDeltaCoalescer>,
        ) -> Result<flume::Receiver<CapturedInputEvent>, CaptureError> {
            Ok(self.0.take().unwrap())
        }
        fn set_forwarding_active(&mut self, _active: bool) {}
        fn stop(&mut self) -> Result<(), CaptureError> {
            Ok(())
        }
    }

    let mut host_coord = SessionCoordinator::start(
        Arc::new(sess_a),
        Box::new(ChannelCapture(Some(cap_rx))),
        Box::new(MockInputEmulation::new()),
        NetworkQuality::WifiJitter, // slow 4ms timer to prove click triggers immediate flush
        true,
    )
    .unwrap();
    host_coord.coalescer().push_delta(14, -7);
    cap_tx
        .send(CapturedInputEvent::MouseButton {
            button: 1,
            pressed: true,
        })
        .unwrap();
    host_coord.step().await.unwrap();
    assert!(host_coord.coalescer().drain().is_empty());

    let mut saw_delta = false;
    let mut saw_button = false;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
    while tokio::time::Instant::now() < deadline && !(saw_delta && saw_button) {
        match tokio::time::timeout(Duration::from_millis(50), sess_b.events().recv_async())
            .await
            .unwrap_or(Err(flume::RecvError::Disconnected))
        {
            Ok(SessionEvent::FastDelta(d)) => {
                assert_eq!((d.dx, d.dy), (14, -7));
                saw_delta = true;
            }
            Ok(SessionEvent::Control(ControlMessage::MouseButton {
                button: 1,
                pressed: true,
            })) => {
                saw_button = true;
            }
            _ => {}
        }
    }
    assert!(saw_delta && saw_button);
}

#[tokio::test]
async fn forced_disconnect_releases_all_held_modifiers_without_stuck_keys() {
    let mut store_a = InMemorySecretStore::new();
    let mut store_b = InMemorySecretStore::new();
    let id_a = DeviceIdentity::load_or_create(&mut store_a).unwrap();
    let id_b = DeviceIdentity::load_or_create(&mut store_b).unwrap();

    let listener = HybridListener::bind(
        loopback_addr(0),
        loopback_addr(0),
        id_b.keypair.clone(),
        "Target",
        HybridConfig {
            heartbeat_interval: Duration::from_millis(80),
            watchdog_timeout: Duration::from_millis(300),
            network_quality: NetworkQuality::Ethernet,
        },
    )
    .await
    .unwrap();
    let addr = listener.local_tcp_addr().unwrap();

    let allow = PeerAuthPolicy::TofuPairing(Arc::new(|_, _| Decision::Allow));
    let allow_srv = allow.clone();
    let accept_task = tokio::spawn(async move { listener.accept(allow_srv).await.unwrap() });
    let sess_host = Arc::new(
        HybridSession::connect_pairing(
            addr,
            loopback_addr(0),
            &id_a.keypair,
            "Host",
            allow,
            HybridConfig {
                heartbeat_interval: Duration::from_millis(80),
                watchdog_timeout: Duration::from_millis(300),
                network_quality: NetworkQuality::Ethernet,
            },
        )
        .await
        .unwrap(),
    );
    let sess_target = Arc::new(accept_task.await.unwrap());

    let released_log = Arc::new(Mutex::new(Vec::<ModifierKey>::new()));
    struct RecordingEmu(Arc<Mutex<Vec<ModifierKey>>>);
    impl InputEmulation for RecordingEmu {
        fn emit(
            &mut self,
            _event: EmulatedInputEvent,
        ) -> Result<(), kvm_input_emulation::EmulationError> {
            Ok(())
        }
        fn release_modifiers(
            &mut self,
            held: &[ModifierKey],
        ) -> Result<(), kvm_input_emulation::EmulationError> {
            self.0.lock().unwrap().extend_from_slice(held);
            Ok(())
        }
    }

    let mut target_coord = SessionCoordinator::start(
        Arc::clone(&sess_target),
        Box::new(MockInputCapture::new()),
        Box::new(RecordingEmu(Arc::clone(&released_log))),
        NetworkQuality::Ethernet,
        false,
    )
    .unwrap();

    let target_task = tokio::spawn(async move { target_coord.run_until_disconnect().await });

    // Host sends LeftAlt + LeftCtrl key-down without ever sending key-up, then drops!
    sess_host
        .send_control(ControlMessage::KeyEvent {
            scan_code: 0,
            virtual_key: VK_LMENU,
            pressed: true,
        })
        .unwrap();
    sess_host
        .send_control(ControlMessage::KeyEvent {
            scan_code: 0,
            virtual_key: VK_LCONTROL,
            pressed: true,
        })
        .unwrap();

    tokio::time::sleep(Duration::from_millis(50)).await;
    sess_host.close();

    let _ = tokio::time::timeout(Duration::from_secs(2), target_task)
        .await
        .expect("target coordinator noticed disconnect")
        .unwrap();

    let released = released_log.lock().unwrap();
    assert!(released.contains(&ModifierKey::LeftAlt));
    assert!(released.contains(&ModifierKey::LeftCtrl));
    let _unused: Option<PeerId> = None;
}
