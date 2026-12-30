use kvm_core::{
    DpiScale, MonitorLink, MonitorRect, NetworkQuality, PeerId, ScreenEdge, StreamCursor,
    StreamInputEvent, StreamSpawnMode, StreamTarget, WindowId, WindowInfo,
};
use kvm_daemon::{MockClipboardProvider, SessionCoordinator};
use kvm_discovery::{DeviceIdentity, InMemorySecretStore};
use kvm_input_capture::mock::MockInputCapture;
use kvm_input_emulation::queued::{MouseJobs, QueuedEmulation};
use kvm_input_emulation::{EmulatedInputEvent, EmulationError, InputEmulation};
use kvm_proto::{
    ControlMessage, Decision, HybridConfig, HybridListener, HybridSession, PeerAuthPolicy,
    SessionEvent, TransportSession,
};
use kvm_stream::{
    EncodedVideoFrame, FRAME_FLAG_KEYFRAME, StreamCodec, VideoFrameCipher,
    derive_stream_auth_token, encode_video_preamble, generate_stream_key,
    read_encrypted_video_frame, write_encrypted_video_frame,
};
use kvm_window_mgr::mock::MockWindowManager;
use kvm_window_mgr::{FocusResult, IconBitmap, WindowManager, WindowMgrError};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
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

    let allow = PeerAuthPolicy::TofuPairing(Arc::new(|_, _| Decision::Allow));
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
            _ = listener.accept(PeerAuthPolicy::PinnedOnly(Arc::new(|_| false))) => {}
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
        changed: Vec::new(),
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn viewer_release_all_and_stream_end_release_what_the_viewer_held() {
    let (id_a, sess_a, _id_b, sess_b, _listener) = make_paired_sessions().await;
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
    let target = StreamTarget::Display {
        monitor_id: r"\\.\DISPLAY2".into(),
        rect_x: 1920,
        rect_y: 0,
        rect_w: 1920,
        rect_h: 1080,
    };
    let press = |button| StreamInputEvent::MouseButton {
        button,
        pressed: true,
    };
    let key_a = StreamInputEvent::KeyEvent {
        scan_code: 0x1E,
        virtual_key: 0x41,
        pressed: true,
    };
    let released_button = EmulatedInputEvent::MouseButton {
        button: 1,
        pressed: false,
    };
    let released_key = EmulatedInputEvent::Key {
        scan_code: 0x1E,
        virtual_key: 0x41,
        pressed: false,
    };

    for end_by_stopping in [false, true] {
        emitted.lock().unwrap().clear();
        coord_a.register_outbound_stream(7, target.clone());
        let mut events = vec![press(1), key_a];
        if !end_by_stopping {
            events.push(StreamInputEvent::ReleaseAll);
        }
        let expected = 2 + usize::from(!end_by_stopping) * 2;
        for event in events {
            sess_b
                .send_control(ControlMessage::WindowStreamInput {
                    stream_id: 7,
                    event,
                })
                .unwrap();
        }
        for _ in 0..8 {
            if emitted.lock().unwrap().len() >= expected {
                break;
            }
            let _ = tokio::time::timeout(Duration::from_secs(2), coord_a.step())
                .await
                .expect("step timeout");
        }
        if end_by_stopping {
            coord_a.unregister_outbound_stream(7);
        }
        let events = emitted.lock().unwrap().clone();
        assert!(events.contains(&released_button), "{events:?}");
        assert!(events.contains(&released_key), "{events:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_mouse_brings_the_cursor_back_from_the_virtual_monitor() {
    let (id_a, sess_a, _id_b, sess_b, _listener) = make_paired_sessions().await;
    let emitted = Arc::new(Mutex::new(Vec::<EmulatedInputEvent>::new()));
    let mut coord = SessionCoordinator::start_full(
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
    coord.set_virtual_rects(vec![(2560, 1600, 4480, 2680)]);
    assert!(coord.process_local_cursor_pos(800, 600).is_none());

    let home = EmulatedInputEvent::MouseMoveAbs { x: 800, y: 600 };
    coord.register_outbound_stream(9, StreamTarget::Window(WindowId(5)));

    // While the peer is using the app, local jitter must not steal the cursor.
    sess_b
        .send_control(ControlMessage::WindowStreamInput {
            stream_id: 9,
            event: StreamInputEvent::MouseWheel {
                delta_x: 0,
                delta_y: 120,
            },
        })
        .unwrap();
    for _ in 0..8 {
        if !emitted.lock().unwrap().is_empty() {
            break;
        }
        let _ = tokio::time::timeout(Duration::from_secs(2), coord.step())
            .await
            .expect("viewer input");
    }
    assert!(coord.process_local_cursor_pos(3000, 1700).is_none());
    assert!(coord.process_local_cursor_pos(3010, 1700).is_none());
    assert!(!emitted.lock().unwrap().contains(&home));

    // The peer went idle: resting there is fine, moving means the local user wants it back.
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert!(coord.process_local_cursor_pos(3010, 1700).is_none());
    assert!(!emitted.lock().unwrap().contains(&home));
    assert!(coord.process_local_cursor_pos(3011, 1700).is_none());
    assert!(emitted.lock().unwrap().contains(&home));
}

fn full_hd(id: &str) -> MonitorRect {
    MonitorRect {
        id: id.into(),
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
        dpi_scale: DpiScale::STANDARD,
    }
}

fn app_window(peer: PeerId, id: u64, title: &str) -> WindowInfo {
    WindowInfo {
        window_id: WindowId(id),
        peer_id: peer,
        app_name: title.to_lowercase(),
        title: title.into(),
        icon_hash: None,
        peer_name: String::new(),
        thumbnail_hash: None,
        is_elevated: false,
        last_active_ms: id,
    }
}

/// A coordinator whose right edge leads to the peer, with streaming and drag turned on.
fn streaming_coordinator(
    session: &Arc<HybridSession>,
    local: PeerId,
    peer: PeerId,
    windows: MockWindowManager,
) -> SessionCoordinator {
    windows.set_monitors(vec![full_hd("MON1")]);
    let mut coord = SessionCoordinator::start_full(
        Arc::clone(session),
        local,
        Box::new(MockInputCapture::new()),
        Box::new(SharedEmu(Arc::default())),
        Box::new(windows),
        Box::new(MockClipboardProvider::default()),
        None,
        NetworkQuality::Ethernet,
        false,
        true,
    )
    .unwrap();
    coord
        .topology_mut()
        .set_peer_monitors(local, vec![full_hd("MON1")]);
    coord
        .topology_mut()
        .set_peer_monitors(peer, vec![full_hd("MON2")]);
    coord.add_monitor_link(MonitorLink {
        source_peer: local,
        source_monitor_id: "MON1".into(),
        source_edge: ScreenEdge::Right,
        target_peer: peer,
        target_monitor_id: "MON2".into(),
    });
    coord.set_window_streaming_flags(true, true);
    coord
}

async fn hold_at_right_edge(coord: &mut SessionCoordinator) -> bool {
    assert!(coord.process_local_cursor_pos(1919, 500).is_none());
    tokio::time::sleep(Duration::from_millis(75)).await;
    coord.process_local_cursor_pos(1919, 500).is_some()
}

async fn step(coord: &mut SessionCoordinator) {
    tokio::time::timeout(Duration::from_secs(2), coord.step())
        .await
        .expect("step timeout")
        .unwrap();
}

async fn next_edge_message(session: &HybridSession) -> ControlMessage {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(2), session.events().recv_async())
            .await
            .expect("peer message timeout")
            .unwrap();
        if let SessionEvent::Control(
            msg
            @ (ControlMessage::ScreenEdgeReturn { .. } | ControlMessage::ScreenEdgeEnter { .. }),
        ) = event
        {
            return msg;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn window_dragged_with_the_peers_mouse_goes_to_the_peer() {
    let (id_a, sess_a, id_b, sess_b, _listener) = make_paired_sessions().await;
    let windows = MockWindowManager::default();
    windows.set_dragged_window(Some(WindowId(55)));
    let mut coord = streaming_coordinator(&sess_a, id_a, id_b, windows);
    let (drag_tx, drag_rx) = flume::unbounded();
    coord.set_drag_stream_sender(drag_tx);

    sess_b
        .send_control(ControlMessage::ScreenEdgeEnter { x: 1900, y: 500 })
        .unwrap();
    sess_b
        .send_control(ControlMessage::MouseButton {
            button: 1,
            pressed: true,
        })
        .unwrap();
    step(&mut coord).await;
    step(&mut coord).await;
    assert!(coord.is_remote_controlling_us());

    assert!(hold_at_right_edge(&mut coord).await);
    assert_eq!(drag_rx.try_recv().ok().map(|d| d.0), Some(WindowId(55)));
    assert!(!coord.is_remote_controlling_us());
    assert!(
        !coord.is_forwarding_active(),
        "the mouse belongs to the peer, so it goes back rather than being forwarded"
    );
    assert!(matches!(
        next_edge_message(&sess_b).await,
        ControlMessage::ScreenEdgeReturn { .. }
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_drag_works_after_the_peers_mouse_was_left_here() {
    let (id_a, sess_a, id_b, sess_b, _listener) = make_paired_sessions().await;
    let windows = MockWindowManager::default();
    windows.set_dragged_window(Some(WindowId(55)));
    let mut coord = streaming_coordinator(&sess_a, id_a, id_b, windows);
    let (drag_tx, drag_rx) = flume::unbounded();
    coord.set_drag_stream_sender(drag_tx);

    sess_b
        .send_control(ControlMessage::ScreenEdgeEnter { x: 1900, y: 500 })
        .unwrap();
    step(&mut coord).await;
    assert!(coord.is_remote_controlling_us());

    assert!(hold_at_right_edge(&mut coord).await);
    assert_eq!(drag_rx.try_recv().ok().map(|d| d.0), Some(WindowId(55)));
    assert!(coord.is_forwarding_active());
    assert!(matches!(
        next_edge_message(&sess_b).await,
        ControlMessage::ScreenEdgeEnter { .. }
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn viewer_dragged_back_is_returned_instead_of_streamed() {
    let (id_a, sess_a, id_b, _sess_b, _listener) = make_paired_sessions().await;
    let windows = MockWindowManager::new(vec![app_window(id_a, 70, "Viewer")]);
    windows.set_own_dragged_window(Some(WindowId(70)));
    let mut coord = streaming_coordinator(&sess_a, id_a, id_b, windows);
    let (drag_tx, drag_rx) = flume::unbounded();
    let (return_tx, return_rx) = flume::unbounded();
    coord.set_drag_stream_sender(drag_tx);
    coord.set_viewer_return_sender(return_tx);
    coord.set_viewer_windows(&[(WindowId(70), WindowId(9))].into());

    assert!(hold_at_right_edge(&mut coord).await);
    assert_eq!(return_rx.try_recv().ok(), Some(WindowId(70)));
    assert!(drag_rx.try_recv().is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streamed_app_is_listed_once() {
    let (id_a, sess_a, id_b, sess_b, _listener) = make_paired_sessions().await;
    let titles = |coord: &SessionCoordinator| -> Vec<(PeerId, String)> {
        let mut all: Vec<_> = coord
            .switcher()
            .aggregator()
            .query("")
            .into_iter()
            .map(|w| (w.peer_id, w.title.clone()))
            .collect();
        all.sort_by(|a, b| a.1.cmp(&b.1));
        all
    };

    // PC that shows the app: its viewer is listed under the app's name, the source is not.
    let windows = MockWindowManager::new(vec![app_window(id_a, 70, "Viewer")]);
    let mut viewer_pc = streaming_coordinator(&sess_a, id_a, id_b, windows);
    sess_b
        .send_control(ControlMessage::WindowListSnapshot {
            peer_id: id_b,
            windows: vec![
                app_window(id_b, 9, "Calculator"),
                app_window(id_b, 10, "Notes"),
            ],
        })
        .unwrap();
    step(&mut viewer_pc).await;
    viewer_pc.set_viewer_windows(&[(WindowId(70), WindowId(9))].into());
    assert_eq!(
        titles(&viewer_pc),
        [
            (id_a, "Calculator".to_string()),
            (id_b, "Notes".to_string())
        ]
    );
    // It sits on this PC, so the switcher has to say which PC the app runs on.
    viewer_pc.switcher_mut().open_overlay();
    let origins: Vec<_> = viewer_pc
        .switcher()
        .overlay_items()
        .into_iter()
        .map(|w| (w.title, w.streamed_from.is_some()))
        .collect();
    assert!(origins.contains(&("Calculator".to_string(), true)));
    assert!(origins.contains(&("Notes".to_string(), false)));
    viewer_pc.switcher_mut().cancel_overlay();
    viewer_pc.set_viewer_windows(&[].into());
    assert_eq!(titles(&viewer_pc).len(), 3);

    // PC that runs the app: the source is hidden for as long as it is streamed.
    let windows = MockWindowManager::new(vec![app_window(id_b, 9, "Calculator")]);
    let mut source_pc = streaming_coordinator(&sess_b, id_b, id_a, windows);
    source_pc.sync_local_windows().unwrap();
    source_pc.register_outbound_stream(1, StreamTarget::Window(WindowId(9)));
    assert!(!titles(&source_pc).iter().any(|(p, _)| *p == id_b));
    source_pc.unregister_outbound_stream(1);
    assert!(titles(&source_pc).iter().any(|(p, _)| *p == id_b));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn viewer_gets_the_apps_cursor_when_it_changes() {
    for (cursor_pos, expected) in [((300, 200), 1), ((1500, 900), 0)] {
        let (id_a, sess_a, id_b, sess_b, _listener) = make_paired_sessions().await;
        let windows = MockWindowManager::new(vec![app_window(id_a, 9, "Notes")]);
        windows.set_capture_rect(WindowId(9), (100, 100, 800, 600));
        windows.set_cursor_pos(Some(cursor_pos));
        windows.set_cursor_shape(Some(StreamCursor::System(32513)));
        let mut coord = streaming_coordinator(&sess_a, id_a, id_b, windows);
        coord.register_outbound_stream(4, StreamTarget::Window(WindowId(9)));
        assert!(!coord.has_pointed_stream());
        sess_b
            .send_control(ControlMessage::WindowStreamInput {
                stream_id: 4,
                event: StreamInputEvent::MouseMoveAbs {
                    u_norm: 16_000,
                    v_norm: 11_000,
                },
            })
            .unwrap();
        step(&mut coord).await;
        for _ in 0..3 {
            coord.sync_stream_cursor();
        }

        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut cursors = Vec::new();
        while let Ok(event) = sess_b.events().try_recv() {
            if let SessionEvent::Control(ControlMessage::WindowStreamCursor { stream_id, cursor }) =
                event
            {
                cursors.push((stream_id, cursor));
            }
        }
        assert_eq!(cursors, vec![(4, StreamCursor::System(32513)); expected]);
    }
}

fn coordinator_with(
    session: &Arc<HybridSession>,
    local: PeerId,
    windows: Vec<WindowInfo>,
) -> SessionCoordinator {
    SessionCoordinator::start_full(
        Arc::clone(session),
        local,
        Box::new(MockInputCapture::new()),
        Box::new(SharedEmu(Arc::new(Mutex::new(Vec::new())))),
        Box::new(MockWindowManager::new(windows)),
        Box::new(MockClipboardProvider::default()),
        None,
        NetworkQuality::Ethernet,
        false,
        true,
    )
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn click_on_a_sent_app_toggles_its_window_on_the_peer() {
    let (id_a, sess_a, id_b, sess_b, _listener) = make_paired_sessions().await;
    // A runs the app and streams it to B.
    let mut host = coordinator_with(&sess_a, id_a, Vec::new());
    host.register_outbound_stream(7, StreamTarget::Window(WindowId(77)));
    let mut shows = coordinator_with(&sess_b, id_b, Vec::new());
    let (stream_ev_tx, stream_ev_rx) = flume::unbounded();
    shows.set_stream_event_sender(stream_ev_tx);

    assert!(!host.peer_used_sent_app_within(Duration::from_secs(5)));
    host.toggle_sent_app_on_peer(7);
    assert!(
        !host.is_forwarding_active(),
        "a taskbar click does not move the mouse to the other PC"
    );

    for _ in 0..6 {
        let _ = tokio::time::timeout(Duration::from_secs(2), shows.step())
            .await
            .expect("step timeout");
        if !stream_ev_rx.is_empty() {
            break;
        }
    }
    assert_eq!(
        stream_ev_rx
            .try_recv()
            .expect("toggle routed to the stream runtime"),
        ControlMessage::WindowStreamToggle { stream_id: 7 }
    );
    assert!(!shows.is_remote_controlling_us());

    // Input from the viewer marks activations on the host as the peer's doing.
    sess_b
        .send_control(ControlMessage::WindowStreamInput {
            stream_id: 7,
            event: StreamInputEvent::FocusRequest,
        })
        .unwrap();
    for _ in 0..6 {
        let _ = tokio::time::timeout(Duration::from_secs(2), host.step())
            .await
            .expect("step timeout");
        if host.peer_used_sent_app_within(Duration::from_secs(5)) {
            break;
        }
    }
    assert!(host.peer_used_sent_app_within(Duration::from_secs(5)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_pc_that_shows_an_app_sets_its_size() {
    let (id_a, sess_a, id_b, sess_b, _listener) = make_paired_sessions().await;
    let mut coord = streaming_coordinator(&sess_a, id_a, id_b, MockWindowManager::default());
    coord.register_outbound_stream(9, StreamTarget::Window(WindowId(5)));
    assert_eq!(coord.app_scale(), None);
    for (stream_id, percent) in [(9, 150), (77, 200)] {
        sess_b
            .send_control(ControlMessage::WindowStreamInput {
                stream_id,
                event: StreamInputEvent::Scale { percent },
            })
            .unwrap();
    }
    for _ in 0..6 {
        let _ = tokio::time::timeout(Duration::from_millis(100), coord.step()).await;
    }
    assert_eq!(
        coord.app_scale(),
        Some(150),
        "not from a stream it doesn't have"
    );
}

/// An app that hangs: bringing it to the front takes as long as `hangs` is set, and it does
/// not count as in front afterwards.
#[derive(Clone, Default)]
struct HangingApp {
    tries: Arc<Mutex<usize>>,
    hangs: Arc<AtomicBool>,
}

impl WindowManager for HangingApp {
    fn list_windows(&self) -> Result<Vec<WindowInfo>, WindowMgrError> {
        Ok(Vec::new())
    }

    fn extract_icon(&self, _: WindowId) -> Result<Option<IconBitmap>, WindowMgrError> {
        Ok(None)
    }

    fn focus_window(&self, _: WindowId) -> Result<FocusResult, WindowMgrError> {
        while self.hangs.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(1));
        }
        *self.tries.lock().unwrap() += 1;
        Ok(FocusResult::Focused)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_streamed_app_that_hangs_does_not_hold_up_the_mouse() {
    let (id_a, sess_a, _id_b, sess_b, _listener) = make_paired_sessions().await;
    let app = HangingApp::default();
    let emitted = Arc::default();
    let emulation = QueuedEmulation::new(
        Box::new(SharedEmu(Arc::clone(&emitted))),
        Box::new(SharedEmu(Arc::clone(&emitted))),
        MouseJobs::default(),
    );
    let mut coord = SessionCoordinator::start_full(
        Arc::clone(&sess_a),
        id_a,
        Box::new(MockInputCapture::new()),
        Box::new(emulation),
        Box::new(app.clone()),
        Box::new(MockClipboardProvider::default()),
        None,
        NetworkQuality::Ethernet,
        false,
        true,
    )
    .unwrap();
    coord.register_outbound_stream(9, StreamTarget::Window(WindowId(5)));

    let wheel = StreamInputEvent::MouseWheel {
        delta_x: 0,
        delta_y: 120,
    };
    let key = StreamInputEvent::KeyEvent {
        scan_code: 0x11,
        virtual_key: 0x57,
        pressed: true,
    };
    let click = StreamInputEvent::MouseButton {
        button: 1,
        pressed: true,
    };
    let send = |event| {
        let input = ControlMessage::WindowStreamInput {
            stream_id: 9,
            event,
        };
        sess_b.send_control(input).unwrap();
    };
    let sent = |count: usize| emitted.lock().unwrap().len() >= count;
    let deadline = Instant::now() + Duration::from_secs(10);
    app.hangs.store(true, Ordering::Release);
    // The scale is applied at once, so the loop got past the others when it is there.
    for event in [wheel, wheel, key, StreamInputEvent::Scale { percent: 150 }] {
        send(event);
    }
    while coord.app_scale().is_none() {
        assert!(Instant::now() < deadline, "the loop waits for the app");
        let _ = tokio::time::timeout(Duration::from_millis(10), coord.step()).await;
    }
    assert!(!sent(1), "the app is still being brought to the front");
    app.hangs.store(false, Ordering::Release);
    while !sent(3) {
        assert!(Instant::now() < deadline);
        let _ = tokio::time::timeout(Duration::from_millis(10), coord.step()).await;
    }
    assert_eq!(*app.tries.lock().unwrap(), 1, "not once for every key");

    send(click);
    while !sent(4) {
        assert!(Instant::now() < deadline);
        let _ = tokio::time::timeout(Duration::from_millis(10), coord.step()).await;
    }
    assert_eq!(*app.tries.lock().unwrap(), 2, "a click tries again");
}
