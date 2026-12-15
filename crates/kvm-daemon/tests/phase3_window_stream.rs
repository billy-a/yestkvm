use kvm_core::{
    DpiScale, MonitorLink, MonitorRect, NetworkQuality, PeerId, ScreenEdge, StreamInputEvent,
    StreamSpawnMode, StreamTarget, WindowId, WindowInfo,
};
use kvm_daemon::{MockClipboardProvider, SessionCoordinator};
use kvm_discovery::{DeviceIdentity, InMemorySecretStore};
use kvm_input_capture::mock::MockInputCapture;
use kvm_input_emulation::{EmulatedInputEvent, EmulationError, InputEmulation};
use kvm_proto::{
    ControlMessage, HybridConfig, HybridListener, HybridSession, PeerAuthPolicy, TransportSession,
};
use kvm_stream::{
    EncodedVideoFrame, FRAME_FLAG_KEYFRAME, StreamCodec, VideoFrameCipher,
    derive_stream_auth_token, encode_video_preamble, generate_stream_key,
    read_encrypted_video_frame, write_encrypted_video_frame,
};
use kvm_window_mgr::mock::MockWindowManager;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

fn loopback_addr(port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
}

async fn make_paired_sessions() -> (
    PeerId,
    Arc<HybridSession>,
    PeerId,
    Arc<HybridSession>,
    HybridListener,
) {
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

    let allow = PeerAuthPolicy::TofuPairing(Arc::new(|_, _| true));
    let connect_fut = HybridSession::connect_pairing(
        addr,
        loopback_addr(0),
        &id_a.keypair,
        "Host",
        allow.clone(),
        HybridConfig::default(),
    );
    let accept_fut = listener.accept(allow);
    let (res_a, res_b) = tokio::join!(connect_fut, accept_fut);
    let sess_a = Arc::new(res_a.unwrap());
    let sess_b = Arc::new(res_b.unwrap());
    (id_a.peer_id(), sess_a, id_b.peer_id(), sess_b, listener)
}

struct SharedEmu(Arc<Mutex<Vec<EmulatedInputEvent>>>);

impl InputEmulation for SharedEmu {
    fn emit(&mut self, event: EmulatedInputEvent) -> Result<(), EmulationError> {
        self.0.lock().unwrap().push(event);
        Ok(())
    }

    fn release_modifiers(&mut self, _held: &[kvm_core::ModifierKey]) -> Result<(), EmulationError> {
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multiplexed_video_socket_broker_authenticates_and_exchanges_frames_on_listen_port() {
    let (_id_a, _sess_a, _id_b, _sess_b, listener) = make_paired_sessions().await;
    let listen_addr = listener.local_tcp_addr().unwrap();
    let broker = listener.video_broker();

    let stream_id = 0xDEAD_BEEF_0001u64;
    let stream_key = generate_stream_key().unwrap();
    let auth_token = derive_stream_auth_token(&stream_key, stream_id);
    let broker_rx = broker.register(stream_id, auth_token);

    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
    let pump_task = tokio::spawn(async move {
        tokio::select! {
            () = listener.pump_video_accepts() => {}
            _ = &mut stop_rx => {}
        }
    });

    // 1. Wrong auth token must NOT fulfill the awaiting broker channel.
    let wrong_token = [0xAAu8; 32];
    let mut rogue = TcpStream::connect(listen_addr).await.unwrap();
    rogue
        .write_all(&encode_video_preamble(stream_id, &wrong_token))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    drop(rogue);

    // 2. Matching auth token on the same listen_port fulfills the stream socket cleanly.
    let mut sender_tcp = TcpStream::connect(listen_addr).await.unwrap();
    sender_tcp
        .write_all(&encode_video_preamble(stream_id, &auth_token))
        .await
        .unwrap();

    let mut receiver_tcp = tokio::time::timeout(Duration::from_secs(2), broker_rx)
        .await
        .expect("broker timeout")
        .expect("broker dropped");

    let tx_cipher = VideoFrameCipher::new(&stream_key, stream_id, 1);
    let rx_cipher = VideoFrameCipher::new(&stream_key, stream_id, 1);
    let frame = EncodedVideoFrame {
        seq: 1,
        pts_us: 16_666,
        width: 1280,
        height: 720,
        flags: FRAME_FLAG_KEYFRAME,
        codec: StreamCodec::H264AnnexB,
        payload: vec![0, 0, 0, 1, 0x67, 0x42, 0xC0, 0x1E],
    };
    write_encrypted_video_frame(&mut sender_tcp, &tx_cipher, &frame)
        .await
        .unwrap();
    let decoded = read_encrypted_video_frame(&mut receiver_tcp, &rx_cipher)
        .await
        .unwrap()
        .expect("received frame");
    assert_eq!(decoded, frame);

    let _ = stop_tx.send(());
    let _ = pump_task.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coordinator_routes_stream_control_and_maps_viewer_input_to_emulation() {
    let (id_a, sess_a, id_b, sess_b, _listener) = make_paired_sessions().await;
    let emitted = Arc::new(Mutex::new(Vec::<EmulatedInputEvent>::new()));

    let win_mgr = MockWindowManager::new(vec![WindowInfo {
        peer_id: id_b,
        peer_name: "Target".into(),
        window_id: WindowId(77),
        app_name: "game.exe".into(),
        title: "Game".into(),
        icon_hash: None,
        thumbnail_hash: None,
        is_elevated: false,
        last_active_ms: 100,
    }]);
    win_mgr.set_window_client_rect(WindowId(77), (100, 200, 1000, 500));
    win_mgr.set_capture_rect(WindowId(77), (90, 160, 1020, 560));

    let mut coord_b = SessionCoordinator::start_full(
        Arc::clone(&sess_b),
        id_b,
        Box::new(MockInputCapture::new()),
        Box::new(SharedEmu(Arc::clone(&emitted))),
        Box::new(win_mgr),
        Box::new(MockClipboardProvider::default()),
        None,
        NetworkQuality::Ethernet,
        false,
        true,
    )
    .unwrap();
    assert_eq!(id_a, sess_b.peer_id());
    let (stream_ev_tx, stream_ev_rx) = flume::unbounded();
    coord_b.set_stream_event_sender(stream_ev_tx);
    coord_b.register_outbound_stream(99, StreamTarget::Window(WindowId(77)));

    // Send a WindowStreamOffer + 4 WindowStreamInput events + 1 unregistered stream ID.
    let stream_key = [0x42u8; 32];
    sess_a
        .send_control(ControlMessage::WindowStreamOffer {
            stream_id: 99,
            window_id: WindowId(77),
            target: StreamTarget::Window(WindowId(77)),
            spawn_mode: StreamSpawnMode::NormalWindow,
            title: "Game".into(),
            app_name: "game.exe".into(),
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_kbps: 12_000,
            stream_key,
            connect_port: None,
        })
        .unwrap();
    sess_a
        .send_control(ControlMessage::WindowStreamInput {
            stream_id: 99,
            event: StreamInputEvent::MouseMoveAbs {
                u_norm: 65535,
                v_norm: 32768,
            },
        })
        .unwrap();
    sess_a
        .send_control(ControlMessage::WindowStreamInput {
            stream_id: 99,
            event: StreamInputEvent::MouseDelta { dx: 12, dy: -8 },
        })
        .unwrap();
    sess_a
        .send_control(ControlMessage::WindowStreamInput {
            stream_id: 99,
            event: StreamInputEvent::MouseButton {
                button: 1,
                pressed: true,
            },
        })
        .unwrap();
    sess_a
        .send_control(ControlMessage::WindowStreamInput {
            stream_id: 99,
            event: StreamInputEvent::KeyEvent {
                scan_code: 0x11,
                virtual_key: 0x57,
                pressed: true,
            },
        })
        .unwrap();
    sess_a
        .send_control(ControlMessage::WindowStreamInput {
            stream_id: 999,
            event: StreamInputEvent::MouseDelta { dx: 99, dy: 99 },
        })
        .unwrap();

    for _ in 0..6 {
        let _ = tokio::time::timeout(Duration::from_secs(2), coord_b.step())
            .await
            .expect("step timeout");
        if emitted.lock().unwrap().len() >= 4 && !stream_ev_rx.is_empty() {
            break;
        }
    }

    let ctrl_msg = stream_ev_rx.try_recv().expect("routed WindowStreamOffer");
    assert!(matches!(
        ctrl_msg,
        ControlMessage::WindowStreamOffer { stream_id: 99, .. }
    ));

    let events = emitted.lock().unwrap().clone();
    assert_eq!(
        events.len(),
        4,
        "unregistered stream_id=999 must be ignored"
    );
    assert_eq!(
        events[0],
        EmulatedInputEvent::MouseMoveAbs { x: 1109, y: 440 }
    );
    assert!(
        coord_b.switcher().is_foreground_window(WindowId(77)),
        "active mouse click on streamed window must auto-focus host window"
    );
    assert_eq!(
        events[1],
        EmulatedInputEvent::MouseMoveDelta { dx: 12, dy: -8 }
    );
    assert_eq!(
        events[2],
        EmulatedInputEvent::MouseButton {
            button: 1,
            pressed: true
        }
    );
    assert_eq!(
        events[3],
        EmulatedInputEvent::Key {
            scan_code: 0x11,
            virtual_key: 0x57,
            pressed: true
        }
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drag_to_edge_is_opt_in_and_clamps_window_after_hold() {
    let (id_a, sess_a, id_b, _sess_b, _listener) = make_paired_sessions().await;
    let emitted = Arc::new(Mutex::new(Vec::<EmulatedInputEvent>::new()));

    let win_mgr = MockWindowManager::default();
    win_mgr.set_monitors(vec![MonitorRect {
        id: "MON1".into(),
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
        dpi_scale: DpiScale::STANDARD,
    }]);
    win_mgr.set_dragged_window(Some(WindowId(55)));

    let mut coord = SessionCoordinator::start_full(
        Arc::clone(&sess_a),
        id_a,
        Box::new(MockInputCapture::new()),
        Box::new(SharedEmu(Arc::clone(&emitted))),
        Box::new(win_mgr),
        Box::new(MockClipboardProvider::default()),
        None,
        NetworkQuality::Ethernet,
        false,
        true,
    )
    .unwrap();

    let (drag_tx, drag_rx) = flume::unbounded();
    coord.set_drag_stream_sender(drag_tx);
    coord.topology_mut().set_peer_monitors(
        id_a,
        vec![MonitorRect {
            id: "MON1".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            dpi_scale: DpiScale::STANDARD,
        }],
    );
    coord.topology_mut().set_peer_monitors(
        id_b,
        vec![MonitorRect {
            id: "MON2".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            dpi_scale: DpiScale::STANDARD,
        }],
    );
    coord.add_monitor_link(MonitorLink {
        source_peer: id_a,
        source_monitor_id: "MON1".into(),
        source_edge: ScreenEdge::Right,
        target_peer: id_b,
        target_monitor_id: "MON2".into(),
    });

    // Disabled by default: edge crossing while dragging must NOT trigger window streaming.
    assert!(!coord.is_window_streaming_enabled());
    let _ = coord.process_local_cursor_pos(1919, 500);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(drag_rx.try_recv().is_err());

    // Opt-in enabled + drag-to-stream enabled: reset forwarding first (in case test edge crossed),
    // re-enable streaming, hold cursor on linked edge >= 50ms while dragging WindowId(55).
    coord.set_forwarding_active(false);
    coord.set_window_streaming_flags(true, true);
    assert!(coord.process_local_cursor_pos(1919, 500).is_none());
    assert!(
        drag_rx.try_recv().is_err(),
        "must not trigger immediately before dwell"
    );

    tokio::time::sleep(Duration::from_millis(75)).await;
    let transitioned = coord.process_local_cursor_pos(1919, 500);
    assert!(
        transitioned.is_some(),
        "drag-to-edge trigger must immediately transition KVM cursor onto peer"
    );
    assert!(coord.is_forwarding_active());
    assert_eq!(drag_rx.try_recv().ok(), Some((WindowId(55), 1, 500)));
    assert_eq!(coord.switcher().active_drag_window(), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn extended_display_pauses_edge_stealing_and_routes_display_input() {
    let (id_a, sess_a, id_b, sess_b, _listener) = make_paired_sessions().await;
    let emitted = Arc::new(Mutex::new(Vec::<EmulatedInputEvent>::new()));

    let mut coord_a = SessionCoordinator::start_full(
        Arc::clone(&sess_a),
        id_a,
        Box::new(MockInputCapture::new()),
        Box::new(SharedEmu(Arc::clone(&emitted))),
        Box::new(MockWindowManager::default()),
        Box::new(MockClipboardProvider::default()),
        None,
        NetworkQuality::Ethernet,
        false,
        true,
    )
    .unwrap();
    coord_a.topology_mut().set_peer_monitors(
        id_a,
        vec![MonitorRect {
            id: "MON1".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            dpi_scale: DpiScale::STANDARD,
        }],
    );
    coord_a.topology_mut().set_peer_monitors(
        id_b,
        vec![MonitorRect {
            id: "MON2".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            dpi_scale: DpiScale::STANDARD,
        }],
    );
    coord_a.add_monitor_link(MonitorLink {
        source_peer: id_a,
        source_monitor_id: "MON1".into(),
        source_edge: ScreenEdge::Right,
        target_peer: id_b,
        target_monitor_id: "MON2".into(),
    });

    // While Extended Display is active, edge crossing must be paused so Windows handles dual monitors natively.
    coord_a.set_extended_display_active(true);
    assert!(coord_a.process_local_cursor_pos(1919, 500).is_none());
    assert!(!coord_a.is_forwarding_active());
    assert!(!coord_a.is_forwarding_active());

    // Stopping Extended Display restores normal KVM edge crossing immediately.
    coord_a.set_extended_display_active(false);
    assert!(coord_a.process_local_cursor_pos(1919, 500).is_some());
    assert!(coord_a.is_forwarding_active());

    // Display stream input maps across display coordinates, and MouseButton release triggers drag_release_tx.
    coord_a.register_outbound_stream(
        101,
        StreamTarget::Display {
            monitor_id: r"\\.\DISPLAY2".into(),
            rect_x: 1920,
            rect_y: 0,
            rect_w: 1920,
            rect_h: 1080,
        },
    );
    let (rel_tx, rel_rx) = flume::unbounded();
    coord_a.set_drag_release_tx(rel_tx);

    sess_b
        .send_control(ControlMessage::WindowStreamInput {
            stream_id: 101,
            event: StreamInputEvent::MouseMoveAbs {
                u_norm: 65535,
                v_norm: 65535,
            },
        })
        .unwrap();
    sess_b
        .send_control(ControlMessage::MouseButton {
            button: 1,
            pressed: false,
        })
        .unwrap();

    for _ in 0..4 {
        let _ = tokio::time::timeout(Duration::from_secs(2), coord_a.step())
            .await
            .expect("step timeout");
        if !rel_rx.is_empty() && !emitted.lock().unwrap().is_empty() {
            break;
        }
    }
    assert!(rel_rx.try_recv().is_ok());
    let events = emitted.lock().unwrap().clone();
    assert!(events.contains(&EmulatedInputEvent::MouseMoveAbs { x: 3839, y: 1079 }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn focus_window_req_exits_fullscreen_for_non_viewer_local_windows() {
    let (_id_a, sess_a, id_b, sess_b, _listener) = make_paired_sessions().await;
    let emitted = Arc::new(Mutex::new(Vec::<EmulatedInputEvent>::new()));

    let win_mgr = MockWindowManager::new(vec![
        WindowInfo {
            peer_id: id_b,
            peer_name: "Target".into(),
            window_id: WindowId(101),
            app_name: "notepad.exe".into(),
            title: "Notes - Notepad".into(),
            icon_hash: None,
            thumbnail_hash: None,
            is_elevated: false,
            last_active_ms: 200,
        },
        WindowInfo {
            peer_id: id_b,
            peer_name: "Target".into(),
            window_id: WindowId(102),
            app_name: "yestkvm.exe".into(),
            title: "Display 2 | Yest KVM Extended Display (F11 fullscreen, Ctrl+Alt+D close)"
                .into(),
            icon_hash: None,
            thumbnail_hash: None,
            is_elevated: false,
            last_active_ms: 300,
        },
    ]);

    let mut coord_b = SessionCoordinator::start_full(
        Arc::clone(&sess_b),
        id_b,
        Box::new(MockInputCapture::new()),
        Box::new(SharedEmu(Arc::clone(&emitted))),
        Box::new(win_mgr),
        Box::new(MockClipboardProvider::default()),
        None,
        NetworkQuality::Ethernet,
        false,
        true,
    )
    .unwrap();
    coord_b.sync_local_windows().unwrap();

    let (fs_tx, fs_rx) = flume::unbounded();
    coord_b.set_exit_fullscreen_tx(fs_tx);

    // Focusing the Yest KVM display viewer itself must NOT exit its fullscreen mode.
    sess_a
        .send_control(ControlMessage::FocusWindowReq {
            window_id: WindowId(102),
            warp_cursor: false,
        })
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), coord_b.step())
        .await
        .expect("step viewer focus");
    assert!(
        fs_rx.try_recv().is_err(),
        "focusing Yest KVM viewer must keep fullscreen"
    );

    // Focusing any other local window (e.g. Notepad) via FocusWindowReq MUST exit viewer fullscreen.
    sess_a
        .send_control(ControlMessage::FocusWindowReq {
            window_id: WindowId(101),
            warp_cursor: false,
        })
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), coord_b.step())
        .await
        .expect("step non-viewer focus");
    assert!(
        fs_rx.try_recv().is_ok(),
        "focusing non-viewer local window must request viewer fullscreen exit"
    );
}
