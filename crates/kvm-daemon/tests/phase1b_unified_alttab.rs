use kvm_core::{ModifierKey, NetworkQuality, PeerId, WindowId, WindowInfo};
use kvm_daemon::SessionCoordinator;
use kvm_discovery::{DeviceIdentity, InMemorySecretStore};
use kvm_input_capture::{CaptureConfig, CaptureError, CapturedInputEvent, InputCapture};
use kvm_input_emulation::{EmulatedInputEvent, EmulationError, InputEmulation};
use kvm_ipc::{IpcClient, IpcRequest, IpcResponse, IpcServer, OverlayIpcEvent};
use kvm_proto::{Decision, HybridConfig, HybridListener, HybridSession, PeerAuthPolicy};
use kvm_window_mgr::mock::MockWindowManager;
use kvm_window_mgr::{FocusResult, IconBitmap, WindowManager, WindowMgrError};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn loopback_addr(port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
}

async fn make_paired_sessions() -> (Arc<HybridSession>, Arc<HybridSession>) {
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
    let sess_host = Arc::new(
        HybridSession::connect_pairing(
            addr,
            loopback_addr(0),
            &id_a.keypair,
            "Host",
            allow,
            HybridConfig::default(),
        )
        .await
        .unwrap(),
    );
    let sess_target = Arc::new(accept_task.await.unwrap());
    (sess_host, sess_target)
}

struct TestCapture {
    tx_keepalive: Option<flume::Sender<CapturedInputEvent>>,
    rx: Option<flume::Receiver<CapturedInputEvent>>,
    forwarding: Arc<AtomicBool>,
    overlay: Arc<AtomicBool>,
}

impl TestCapture {
    fn new() -> (
        Self,
        flume::Sender<CapturedInputEvent>,
        Arc<AtomicBool>,
        Arc<AtomicBool>,
    ) {
        let (tx, rx) = flume::unbounded();
        let fwd = Arc::new(AtomicBool::new(false));
        let ov = Arc::new(AtomicBool::new(false));
        (
            Self {
                tx_keepalive: Some(tx.clone()),
                rx: Some(rx),
                forwarding: Arc::clone(&fwd),
                overlay: Arc::clone(&ov),
            },
            tx,
            fwd,
            ov,
        )
    }
}

impl InputCapture for TestCapture {
    fn start(
        &mut self,
        _config: CaptureConfig,
        _coalescer: Arc<kvm_core::LockFreeDeltaCoalescer>,
    ) -> Result<flume::Receiver<CapturedInputEvent>, CaptureError> {
        Ok(self.rx.take().unwrap())
    }
    fn set_forwarding_active(&mut self, active: bool) {
        self.forwarding.store(active, Ordering::Release);
    }
    fn set_overlay_active(&mut self, active: bool) {
        self.overlay.store(active, Ordering::Release);
    }
    fn stop(&mut self) -> Result<(), CaptureError> {
        self.tx_keepalive = None;
        Ok(())
    }
}

#[derive(Default)]
struct SharedEmuState {
    events: Mutex<Vec<EmulatedInputEvent>>,
}

struct SharedEmu(Arc<SharedEmuState>);

impl InputEmulation for SharedEmu {
    fn emit(&mut self, event: EmulatedInputEvent) -> Result<(), EmulationError> {
        self.0.events.lock().unwrap().push(event);
        Ok(())
    }
    fn release_modifiers(&mut self, _held: &[ModifierKey]) -> Result<(), EmulationError> {
        Ok(())
    }
}

struct CountingWindowMgr {
    inner: MockWindowManager,
    extract_calls: Arc<AtomicU64>,
    focused_ids: Arc<Mutex<Vec<WindowId>>>,
}

impl CountingWindowMgr {
    fn new(inner: MockWindowManager) -> Self {
        Self {
            inner,
            extract_calls: Arc::new(AtomicU64::new(0)),
            focused_ids: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl WindowManager for CountingWindowMgr {
    fn list_windows(&self) -> Result<Vec<WindowInfo>, WindowMgrError> {
        self.inner.list_windows()
    }
    fn extract_icon(&self, window_id: WindowId) -> Result<Option<IconBitmap>, WindowMgrError> {
        self.extract_calls.fetch_add(1, Ordering::Relaxed);
        self.inner.extract_icon(window_id)
    }
    fn focus_window(&self, window_id: WindowId) -> Result<FocusResult, WindowMgrError> {
        self.focused_ids.lock().unwrap().push(window_id);
        self.inner.focus_window(window_id)
    }
    fn window_center(&self, window_id: WindowId) -> Result<Option<(i32, i32)>, WindowMgrError> {
        self.inner.window_center(window_id)
    }
}

#[tokio::test]
async fn cross_pc_window_sync_deduplicates_icons_via_sha256() {
    let (sess_host, sess_target) = make_paired_sessions().await;
    let target_peer = PeerId::from_bytes([2u8; 32]);

    let mock_target = MockWindowManager::new(vec![WindowInfo {
        peer_id: target_peer,
        peer_name: "Laptop".into(),
        window_id: WindowId(101),
        app_name: "Chrome".into(),
        title: "Docs".into(),
        icon_hash: None,
        thumbnail_hash: None,
        is_elevated: false,
        last_active_ms: 50,
    }]);
    let icon = IconBitmap {
        width: 4,
        height: 4,
        rgba: vec![0x77u8; 4 * 4 * 4],
    };
    let expected_hash = icon.sha256();
    mock_target.set_icon(WindowId(101), icon);

    let (host_cap, _, _, _) = TestCapture::new();
    let (target_cap, _, _, _) = TestCapture::new();
    let (overlay_tx, overlay_rx) = flume::unbounded();

    let mut host_coord = SessionCoordinator::start_with_windows(
        Arc::clone(&sess_host),
        Box::new(host_cap),
        Box::new(SharedEmu(Arc::new(SharedEmuState::default()))),
        Box::new(MockWindowManager::default()),
        Some(overlay_tx),
        NetworkQuality::Ethernet,
        false,
    )
    .unwrap();

    let mut target_coord = SessionCoordinator::start_with_windows(
        Arc::clone(&sess_target),
        Box::new(target_cap),
        Box::new(SharedEmu(Arc::new(SharedEmuState::default()))),
        Box::new(mock_target),
        None,
        NetworkQuality::Ethernet,
        false,
    )
    .unwrap();

    // First sync: Host should request icon once and cache it under `expected_hash`.
    target_coord.sync_local_windows().unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut loaded_count = 0usize;
    while tokio::time::Instant::now() < deadline && loaded_count == 0 {
        tokio::select! {
            _ = host_coord.step() => {}
            _ = target_coord.step() => {}
            ev = overlay_rx.recv_async() => {
                if let Ok(OverlayIpcEvent::IconLoaded { hash, width, height, rgba }) = ev {
                    assert_eq!(hash, expected_hash);
                    assert_eq!((width, height), (4, 4));
                    assert_eq!(rgba.len(), 64);
                    loaded_count += 1;
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
    }
    assert_eq!(loaded_count, 1);
    assert!(
        host_coord
            .switcher()
            .get_cached_icon(&expected_hash)
            .is_some()
    );

    // Second sync: icon hash is already cached -> zero additional IconLoaded events!
    target_coord.sync_local_windows().unwrap();
    let second_deadline = tokio::time::Instant::now() + Duration::from_millis(80);
    while tokio::time::Instant::now() < second_deadline {
        tokio::select! {
            _ = host_coord.step() => {}
            _ = target_coord.step() => {}
            ev = overlay_rx.recv_async() => {
                if let Ok(OverlayIpcEvent::IconLoaded { .. }) = ev {
                    panic!("duplicate IconLoaded emitted on cached icon hash");
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(10)) => {}
        }
    }
}

#[tokio::test]
async fn unified_alttab_fuzzy_search_and_remote_focus_handoff() {
    let (sess_host, sess_target) = make_paired_sessions().await;

    let host_mock = MockWindowManager::new(vec![WindowInfo {
        peer_id: PeerId::from_bytes([0u8; 32]),
        peer_name: "Host".into(),
        window_id: WindowId(10),
        app_name: "VS Code".into(),
        title: "coalescer.rs".into(),
        icon_hash: None,
        thumbnail_hash: None,
        is_elevated: false,
        last_active_ms: 500,
    }]);

    let target_mock = MockWindowManager::new(vec![
        WindowInfo {
            peer_id: PeerId::from_bytes([2u8; 32]),
            peer_name: "Laptop".into(),
            window_id: WindowId(201),
            app_name: "Terminal".into(),
            title: "cargo check".into(),
            icon_hash: None,
            thumbnail_hash: None,
            is_elevated: false,
            last_active_ms: 100,
        },
        WindowInfo {
            peer_id: PeerId::from_bytes([2u8; 32]),
            peer_name: "Laptop".into(),
            window_id: WindowId(202),
            app_name: "Chrome".into(),
            title: "Pull Request #42".into(),
            icon_hash: None,
            thumbnail_hash: None,
            is_elevated: false,
            last_active_ms: 300,
        },
    ]);
    target_mock.set_window_center(WindowId(202), (800, 450));

    let target_counter = CountingWindowMgr::new(target_mock);
    let target_focused = Arc::clone(&target_counter.focused_ids);

    let (host_cap, host_cap_tx, host_fwd_flag, host_overlay_flag) = TestCapture::new();
    let (target_cap, _, _, _) = TestCapture::new();
    let target_emu_state = Arc::new(SharedEmuState::default());
    let (overlay_tx, overlay_rx) = flume::unbounded();

    let mut host_coord = SessionCoordinator::start_with_windows(
        Arc::clone(&sess_host),
        Box::new(host_cap),
        Box::new(SharedEmu(Arc::new(SharedEmuState::default()))),
        Box::new(host_mock),
        Some(overlay_tx),
        NetworkQuality::Ethernet,
        false,
    )
    .unwrap();

    let mut target_coord = SessionCoordinator::start_with_windows(
        Arc::clone(&sess_target),
        Box::new(target_cap),
        Box::new(SharedEmu(Arc::clone(&target_emu_state))),
        Box::new(target_counter),
        None,
        NetworkQuality::Ethernet,
        false,
    )
    .unwrap();

    target_coord.sync_local_windows().unwrap();
    // Drain initial WindowListSnapshot into host switcher
    let sync_deadline = tokio::time::Instant::now() + Duration::from_millis(200);
    while tokio::time::Instant::now() < sync_deadline
        && host_coord.switcher().aggregator().len() < 2
    {
        tokio::select! {
            _ = host_coord.step() => {}
            _ = target_coord.step() => {}
            _ = tokio::time::sleep(Duration::from_millis(10)) => {}
        }
    }
    assert_eq!(host_coord.switcher().aggregator().len(), 2);

    // User presses Alt+Tab -> types "pr42" -> releases Alt (OverlayCommit) -> presses 'A' key
    host_cap_tx
        .send(CapturedInputEvent::OverlayTrigger)
        .unwrap();
    host_coord.step().await.unwrap();
    assert!(host_overlay_flag.load(Ordering::Acquire));

    for ch in ['p', 'r', '4', '2'] {
        host_cap_tx
            .send(CapturedInputEvent::OverlayQueryChar(ch))
            .unwrap();
        host_coord.step().await.unwrap();
    }
    host_cap_tx.send(CapturedInputEvent::OverlayCommit).unwrap();
    host_coord.step().await.unwrap();

    assert!(!host_overlay_flag.load(Ordering::Acquire));
    assert!(host_coord.is_forwarding_active());
    assert!(host_fwd_flag.load(Ordering::Acquire));

    host_cap_tx
        .send(CapturedInputEvent::Key {
            scan_code: 0x1E,
            virtual_key: 0x41,
            pressed: true,
        })
        .unwrap();
    host_coord.step().await.unwrap();

    let handoff_deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while tokio::time::Instant::now() < handoff_deadline {
        let focused_done = target_focused.lock().unwrap().contains(&WindowId(202));
        let key_done = target_emu_state.events.lock().unwrap().iter().any(|e| {
            matches!(
                e,
                EmulatedInputEvent::Key {
                    virtual_key: 0x41,
                    ..
                }
            )
        });
        if focused_done && key_done {
            break;
        }
        tokio::select! {
            _ = host_coord.step() => {}
            _ = target_coord.step() => {}
            _ = tokio::time::sleep(Duration::from_millis(10)) => {}
        }
    }

    assert_eq!(*target_focused.lock().unwrap(), vec![WindowId(202)]);
    let target_events = target_emu_state.events.lock().unwrap();
    assert!(target_events.contains(&EmulatedInputEvent::MouseMoveAbs { x: 800, y: 450 }));
    assert!(target_events.contains(&EmulatedInputEvent::Key {
        scan_code: 0x1E,
        virtual_key: 0x41,
        pressed: true,
    }));

    let mut saw_show = false;
    let mut saw_update = false;
    let mut saw_hide = false;
    while let Ok(ev) = overlay_rx.try_recv() {
        match ev {
            OverlayIpcEvent::Show { entries, .. } => {
                assert_eq!(entries.len(), 3);
                saw_show = true;
            }
            OverlayIpcEvent::Update { entries, .. } => {
                if entries.len() == 1 && entries[0].window_id == WindowId(202) {
                    saw_update = true;
                }
            }
            OverlayIpcEvent::Hide => saw_hide = true,
            OverlayIpcEvent::IconLoaded { .. } => {}
            OverlayIpcEvent::ShowSettings => {}
        }
    }
    assert!(saw_show && saw_update && saw_hide);
}

#[tokio::test]
async fn uipi_elevated_window_returns_elevated_denied_and_surfaces_badge() {
    let (sess_host, sess_target) = make_paired_sessions().await;

    let target_mock = MockWindowManager::new(vec![WindowInfo {
        peer_id: PeerId::from_bytes([2u8; 32]),
        peer_name: "Workstation".into(),
        window_id: WindowId(303),
        app_name: "Taskmgr".into(),
        title: "Task Manager (Administrator)".into(),
        icon_hash: None,
        thumbnail_hash: None,
        is_elevated: true,
        last_active_ms: 999,
    }]);

    let (host_cap, host_cap_tx, _, _) = TestCapture::new();
    let (target_cap, _, _, _) = TestCapture::new();
    let (overlay_tx, overlay_rx) = flume::unbounded();

    let mut host_coord = SessionCoordinator::start_with_windows(
        Arc::clone(&sess_host),
        Box::new(host_cap),
        Box::new(SharedEmu(Arc::new(SharedEmuState::default()))),
        Box::new(MockWindowManager::default()),
        Some(overlay_tx),
        NetworkQuality::Ethernet,
        false,
    )
    .unwrap();

    let mut target_coord = SessionCoordinator::start_with_windows(
        Arc::clone(&sess_target),
        Box::new(target_cap),
        Box::new(SharedEmu(Arc::new(SharedEmuState::default()))),
        Box::new(target_mock),
        None,
        NetworkQuality::Ethernet,
        false,
    )
    .unwrap();

    target_coord.sync_local_windows().unwrap();
    let sync_deadline = tokio::time::Instant::now() + Duration::from_millis(200);
    while tokio::time::Instant::now() < sync_deadline
        && host_coord.switcher().aggregator().is_empty()
    {
        tokio::select! {
            _ = host_coord.step() => {}
            _ = target_coord.step() => {}
            _ = tokio::time::sleep(Duration::from_millis(10)) => {}
        }
    }

    host_cap_tx
        .send(CapturedInputEvent::OverlayTrigger)
        .unwrap();
    host_coord.step().await.unwrap();

    let show_ev = overlay_rx.recv().unwrap();
    match show_ev {
        OverlayIpcEvent::Show { entries, .. } => {
            assert_eq!(entries.len(), 1);
            assert!(entries[0].is_elevated);
        }
        other => panic!("expected Show event, got {other:?}"),
    }

    host_cap_tx.send(CapturedInputEvent::OverlayCommit).unwrap();
    host_coord.step().await.unwrap();

    // Target handles FocusWindowReq -> returns FocusOutcome::ElevatedDenied without panicking
    let resp_deadline = tokio::time::Instant::now() + Duration::from_millis(300);
    while tokio::time::Instant::now() < resp_deadline {
        tokio::select! {
            res = host_coord.step() => { res.unwrap(); }
            res = target_coord.step() => { res.unwrap(); }
            _ = tokio::time::sleep(Duration::from_millis(10)) => {}
        }
    }
    assert!(!sess_host.is_closed());
    assert!(!sess_target.is_closed());
}

#[tokio::test]
async fn local_ipc_named_pipe_serves_status_windows_and_overlay_events() {
    let pid = std::process::id();
    #[cfg(windows)]
    let endpoint = format!(r"\\.\pipe\yestkvm-phase1b-ipc-{pid}");
    #[cfg(not(windows))]
    let endpoint = format!("/tmp/yestkvm-phase1b-ipc-{pid}.sock");

    let mut server = IpcServer::bind(&endpoint).unwrap();
    let srv_task = tokio::spawn(async move {
        let mut conn = server.accept().await.unwrap();
        assert_eq!(conn.recv::<IpcRequest>().await.unwrap(), IpcRequest::Ping);
        conn.send(&IpcResponse::Pong {
            version: "0.1.0".into(),
        })
        .await
        .unwrap();

        assert_eq!(
            conn.recv::<IpcRequest>().await.unwrap(),
            IpcRequest::GetStatus
        );
        conn.send(&IpcResponse::Status {
            active_peer: None,
            peer_count: 1,
            window_count: 2,
        })
        .await
        .unwrap();

        assert_eq!(
            conn.recv::<IpcRequest>().await.unwrap(),
            IpcRequest::ListWindows {
                filter: "coal".into()
            }
        );
        conn.send(&IpcResponse::Windows(vec![WindowInfo {
            peer_id: PeerId::from_bytes([1u8; 32]),
            peer_name: "Host".into(),
            window_id: WindowId(7),
            app_name: "VS Code".into(),
            title: "coalescer.rs".into(),
            icon_hash: None,
            thumbnail_hash: None,
            is_elevated: false,
            last_active_ms: 42,
        }]))
        .await
        .unwrap();

        assert_eq!(
            conn.recv::<IpcRequest>().await.unwrap(),
            IpcRequest::SubscribeOverlay
        );
        conn.send(&IpcResponse::OverlayEvent(OverlayIpcEvent::Show {
            query: String::new(),
            selected_index: 0,
            entries: vec![],
        }))
        .await
        .unwrap();
        conn.send(&IpcResponse::OverlayEvent(OverlayIpcEvent::Hide))
            .await
            .unwrap();
    });

    let mut client = IpcClient::connect(&endpoint).await.unwrap();
    assert_eq!(
        client.request(&IpcRequest::Ping).await.unwrap(),
        IpcResponse::Pong {
            version: "0.1.0".into()
        }
    );
    assert_eq!(
        client.request(&IpcRequest::GetStatus).await.unwrap(),
        IpcResponse::Status {
            active_peer: None,
            peer_count: 1,
            window_count: 2
        }
    );
    match client
        .request(&IpcRequest::ListWindows {
            filter: "coal".into(),
        })
        .await
        .unwrap()
    {
        IpcResponse::Windows(w) => {
            assert_eq!(w.len(), 1);
            assert_eq!(w[0].title, "coalescer.rs");
        }
        other => panic!("unexpected response: {other:?}"),
    }

    client
        .send_only(&IpcRequest::SubscribeOverlay)
        .await
        .unwrap();
    assert!(matches!(
        client.recv_response().await.unwrap(),
        IpcResponse::OverlayEvent(OverlayIpcEvent::Show { .. })
    ));
    assert_eq!(
        client.recv_response().await.unwrap(),
        IpcResponse::OverlayEvent(OverlayIpcEvent::Hide)
    );
    srv_task.await.unwrap();
}
