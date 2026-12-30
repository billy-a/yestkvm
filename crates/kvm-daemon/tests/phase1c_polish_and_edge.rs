use kvm_core::{
    DpiScale, MonitorLink, MonitorRect, NetworkQuality, Options, PeerId, PeerProblem, ScreenEdge,
    StreamInputEvent, StreamTarget, WindowId, WindowInfo,
};
use kvm_daemon::clipboard::encode_rgba_png;
use kvm_daemon::clipboard_files::{FileFetcher, FileServer, Outbox, RemoteFile};
use kvm_daemon::{
    CLIPBOARD_CHUNK_SIZE, ClipboardPayload, ClipboardProvider, MockClipboardProvider,
    SessionCoordinator,
};
use kvm_discovery::{DeviceIdentity, InMemorySecretStore};
use kvm_input_capture::mock::MockInputCapture;
use kvm_input_capture::{CaptureConfig, CaptureError, CapturedInputEvent, InputCapture};
use kvm_input_emulation::queued::{MouseJobs, QueuedEmulation};
use kvm_input_emulation::{EmulatedInputEvent, EmulationError, InputEmulation};
use kvm_ipc::{
    DaemonConfigSummary, DiagnosticsSnapshot, DiscoveredPeerItem, IpcClient, IpcRequest,
    IpcResponse, IpcServer, PeerMonitorItem, PendingPairingInfo, SetupStateSnapshot,
};
use kvm_proto::{
    ControlMessage, Decision, HybridConfig, HybridListener, HybridSession, PeerAuthPolicy,
    TransportSession,
};
use kvm_window_mgr::macos_logic::{
    MACOS_ELECTRON_MAX_ATTEMPTS, MacosAttemptResult, MacosElectronRetryPolicy, MacosFocusOutcome,
    MacosPermissions, MacosShortcutMode, SecureInputDecision, evaluate_secure_input,
};
use kvm_window_mgr::mock::MockWindowManager;
use kvm_window_mgr::{FocusResult, IconBitmap, WindowManager, WindowMgrError};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpSocket, UdpSocket};

fn loopback_addr(port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
}

type Sessions = (PeerId, Arc<HybridSession>, PeerId, Arc<HybridSession>);

async fn make_paired_sessions() -> Sessions {
    connect_sessions(None).await
}

/// Two PCs that are connected directly, or through a [`BadNetwork`].
async fn connect_sessions(bad_network: Option<Arc<BadNetwork>>) -> Sessions {
    let mut store_a = InMemorySecretStore::new();
    let mut store_b = InMemorySecretStore::new();
    let id_a = DeviceIdentity::load_or_create(&mut store_a).unwrap();
    let id_b = DeviceIdentity::load_or_create(&mut store_b).unwrap();

    let (udp_a, udp_b) = match bad_network {
        Some(_) => (loopback_addr(free_port()), loopback_addr(free_port())),
        None => (loopback_addr(0), loopback_addr(0)),
    };
    let listener = HybridListener::bind(
        loopback_addr(0),
        udp_b,
        id_b.keypair.clone(),
        "Target",
        HybridConfig::default(),
    )
    .await
    .unwrap();
    let mut addr = listener.local_tcp_addr().unwrap();
    if let Some(net) = bad_network {
        addr = net.between(udp_a, udp_b, addr).await;
    }

    let allow = PeerAuthPolicy::TofuPairing(Arc::new(|_, _| Decision::Allow));
    let allow_srv = allow.clone();
    let accept_task = tokio::spawn(async move { listener.accept(allow_srv).await.unwrap() });
    let sess_a = Arc::new(
        HybridSession::connect_pairing(
            addr,
            udp_a,
            &id_a.keypair,
            "Host",
            allow,
            HybridConfig::default(),
        )
        .await
        .unwrap(),
    );
    let sess_b = Arc::new(accept_task.await.unwrap());
    (id_a.peer_id(), sess_a, id_b.peer_id(), sess_b)
}

fn free_port() -> u16 {
    std::net::UdpSocket::bind(loopback_addr(0))
        .and_then(|socket| socket.local_addr())
        .unwrap()
        .port()
}

struct Random(u64);

impl Random {
    fn below(&mut self, limit: u32) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) % u64::from(limit)) as u32
    }
}

/// Wi-Fi on a bad day. Movement (UDP) gets lost, late and out of order. The rest (TCP) arrives in
/// order, but stops for up to 350 ms when a packet has to be sent again. While it is cut nothing
/// arrives, and TCP catches up afterwards.
struct BadNetwork {
    random: Mutex<Random>,
    cut: AtomicBool,
}

impl BadNetwork {
    const NEAR_A: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);
    const NEAR_B: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 3);

    fn new(seed: u64) -> Arc<Self> {
        Arc::new(Self {
            random: Mutex::new(Random(seed)),
            cut: AtomicBool::new(false),
        })
    }

    fn cut(&self, cut: bool) {
        self.cut.store(cut, Ordering::Relaxed);
    }

    fn is_cut(&self) -> bool {
        self.cut.load(Ordering::Relaxed)
    }

    /// Returns the address where PC-A finds PC-B.
    async fn between(
        self: Arc<Self>,
        a: SocketAddr,
        b: SocketAddr,
        b_tcp: SocketAddr,
    ) -> SocketAddr {
        let net = self;
        // Each PC answers to the address the other one seems to have.
        let for_a = Arc::new(UdpSocket::bind((Self::NEAR_A, b.port())).await.unwrap());
        let for_b = Arc::new(UdpSocket::bind((Self::NEAR_B, a.port())).await.unwrap());
        tokio::spawn(Arc::clone(&net).carry_movement(Arc::clone(&for_a), Arc::clone(&for_b), b));
        tokio::spawn(Arc::clone(&net).carry_movement(for_b, for_a, a));

        let door = TcpListener::bind((Self::NEAR_A, 0)).await.unwrap();
        let address = door.local_addr().unwrap();
        tokio::spawn(async move {
            let (to_a, _) = door.accept().await.unwrap();
            let socket = TcpSocket::new_v4().unwrap();
            socket.bind((Self::NEAR_B, 0).into()).unwrap();
            let to_b = socket.connect(b_tcp).await.unwrap();
            let (a_read, a_write) = to_a.into_split();
            let (b_read, b_write) = to_b.into_split();
            tokio::spawn(Arc::clone(&net).carry_the_rest(a_read, b_write));
            tokio::spawn(net.carry_the_rest(b_read, a_write));
        });
        address
    }

    fn below(&self, limit: u32) -> u32 {
        self.random.lock().unwrap().below(limit)
    }

    async fn carry_movement(
        self: Arc<Self>,
        from: Arc<UdpSocket>,
        via: Arc<UdpSocket>,
        to: SocketAddr,
    ) {
        let mut packet = [0; 512];
        while let Ok((len, _)) = from.recv_from(&mut packet).await {
            if self.is_cut() {
                continue;
            }
            let late = match self.below(100) {
                0..15 => continue,
                15..25 => 30 + self.below(120),
                _ => self.below(12),
            };
            let (packet, via) = (packet[..len].to_vec(), Arc::clone(&via));
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(late.into())).await;
                let _ = via.send_to(&packet, to).await;
            });
        }
    }

    async fn carry_the_rest(self: Arc<Self>, mut from: OwnedReadHalf, mut to: OwnedWriteHalf) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let net = Arc::clone(&self);
        tokio::spawn(async move {
            while let Some((due, bytes)) = rx.recv().await {
                tokio::time::sleep_until(due).await;
                while net.is_cut() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                let bytes: Vec<u8> = bytes;
                if to.write_all(&bytes).await.is_err() {
                    return;
                }
            }
        });
        let mut buffer = [0; 4096];
        while let Ok(len @ 1..) = from.read(&mut buffer).await {
            let late = match self.below(100) {
                0..6 => 150 + self.below(200),
                _ => self.below(12),
            };
            let due = tokio::time::Instant::now() + Duration::from_millis(late.into());
            if tx.send((due, buffer[..len].to_vec())).is_err() {
                return;
            }
        }
    }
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

/// Input that the test sends itself.
struct ChannelCapture {
    rx: Option<flume::Receiver<CapturedInputEvent>>,
}

impl InputCapture for ChannelCapture {
    fn start(
        &mut self,
        _config: CaptureConfig,
        _coalescer: Arc<kvm_core::LockFreeDeltaCoalescer>,
    ) -> Result<flume::Receiver<CapturedInputEvent>, CaptureError> {
        Ok(self.rx.take().unwrap())
    }
    fn set_forwarding_active(&mut self, _active: bool) {}
    fn set_overlay_active(&mut self, _active: bool) {}
    fn stop(&mut self) -> Result<(), CaptureError> {
        Ok(())
    }
}

struct SharedClipboard(Arc<MockClipboardProvider>);

impl ClipboardProvider for SharedClipboard {
    fn sequence_number(&self) -> u64 {
        self.0.sequence_number()
    }

    fn read(&self) -> Result<Option<ClipboardPayload>, String> {
        self.0.read()
    }

    fn write(&self, payload: &ClipboardPayload) -> Result<(), String> {
        self.0.write(payload)
    }
}

struct SharedWindowMgr(Arc<MockWindowManager>);

impl WindowManager for SharedWindowMgr {
    fn cover_cursor(&self, place: Option<(i32, i32)>) {
        self.0.cover_cursor(place);
    }

    fn list_windows(&self) -> Result<Vec<kvm_core::WindowInfo>, WindowMgrError> {
        self.0.list_windows()
    }

    fn extract_icon(
        &self,
        window_id: kvm_core::WindowId,
    ) -> Result<Option<IconBitmap>, WindowMgrError> {
        self.0.extract_icon(window_id)
    }

    fn focus_window(&self, window_id: kvm_core::WindowId) -> Result<FocusResult, WindowMgrError> {
        self.0.focus_window(window_id)
    }

    fn window_center(
        &self,
        window_id: kvm_core::WindowId,
    ) -> Result<Option<(i32, i32)>, WindowMgrError> {
        self.0.window_center(window_id)
    }

    fn list_monitors(&self) -> Result<Vec<MonitorRect>, WindowMgrError> {
        self.0.list_monitors()
    }

    fn cursor_pos(&self) -> Option<(i32, i32)> {
        self.0.cursor_pos()
    }

    fn any_mouse_button_held(&self) -> bool {
        self.0.any_mouse_button_held()
    }

    fn input_blocked(&self) -> bool {
        self.0.input_blocked()
    }

    fn active_drag_window(&self) -> Option<WindowId> {
        self.0.active_drag_window()
    }

    fn cancel_drag_and_clamp(&self, window_id: WindowId) {
        self.0.cancel_drag_and_clamp(window_id);
    }

    fn stay_awake(&self, screen_too: bool) {
        self.0.stay_awake(screen_too);
    }
}

#[tokio::test]
async fn clipboard_text_and_png_replicate_over_encrypted_loopback_without_echo() {
    let (id_a, sess_a, id_b, sess_b) = make_paired_sessions().await;

    let clip_a = Arc::new(MockClipboardProvider::new(None));
    let clip_b = Arc::new(MockClipboardProvider::new(None));

    let mut coord_a = SessionCoordinator::start_full(
        Arc::clone(&sess_a),
        id_a,
        Box::new(MockInputCapture::new()),
        Box::new(SharedEmu(Arc::new(Mutex::new(Vec::new())))),
        Box::new(MockWindowManager::default()),
        Box::new(SharedClipboard(Arc::clone(&clip_a))),
        None,
        NetworkQuality::WifiGood,
        false,
        true,
    )
    .unwrap();

    let mut coord_b = SessionCoordinator::start_full(
        Arc::clone(&sess_b),
        id_b,
        Box::new(MockInputCapture::new()),
        Box::new(SharedEmu(Arc::new(Mutex::new(Vec::new())))),
        Box::new(MockWindowManager::default()),
        Box::new(SharedClipboard(Arc::clone(&clip_b))),
        None,
        NetworkQuality::WifiGood,
        false,
        true,
    )
    .unwrap();

    let b_task = tokio::spawn(async move {
        let mut poll = tokio::time::interval(Duration::from_millis(15));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => break,
                _ = poll.tick() => {
                    // Continuously attempt local poll on target B to prove zero echo loop back to A.
                    let _ = coord_b.sync_clipboard_now();
                }
                res = coord_b.step() => {
                    if !matches!(res, Ok(None)) {
                        break;
                    }
                }
            }
        }
    });

    // 1. Replicate UTF-8 text.
    clip_a.set_local(Some(ClipboardPayload::Text(
        "yestkvm Phase 1C clipboard 🚀".into(),
    )));
    let sent_text = coord_a.sync_clipboard_now().unwrap();
    assert_eq!(sent_text, 2);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        if clip_b.snapshot()
            == Some(ClipboardPayload::Text(
                "yestkvm Phase 1C clipboard 🚀".into(),
            ))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        clip_b.snapshot(),
        Some(ClipboardPayload::Text(
            "yestkvm Phase 1C clipboard 🚀".into()
        ))
    );

    // Drain any transient events on A and confirm clip_b did NOT echo text back to A.
    clip_a.set_local(None);
    for _ in 0..3 {
        let _ = tokio::time::timeout(Duration::from_millis(20), coord_a.step()).await;
    }
    assert_eq!(clip_a.snapshot(), None);

    // 2. Replicate >16 KiB high-entropy PNG (chunked on Bulk priority lane).
    let width = 160u32;
    let height = 160u32;
    let mut rgba = vec![0u8; (width * height * 4) as usize];
    let mut seed: u32 = 0x1357_9BDF;
    for byte in &mut rgba {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        *byte = (seed >> 24) as u8;
    }
    let png_bytes = encode_rgba_png(width, height, &rgba).unwrap();
    assert!(png_bytes.len() > CLIPBOARD_CHUNK_SIZE);

    clip_a.set_local(Some(ClipboardPayload::Png(png_bytes.clone())));
    let sent_png_msgs = coord_a.sync_clipboard_now().unwrap();
    assert!(sent_png_msgs >= 3);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        if clip_b.snapshot() == Some(ClipboardPayload::Png(png_bytes.clone())) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(clip_b.snapshot(), Some(ClipboardPayload::Png(png_bytes)));

    sess_a.close();
    sess_b.close();
    let _ = b_task.await;
}

/// Runs one PC's session loop: its own steps, plus messages from the file worker threads.
async fn run_with_files(
    mut coord: SessionCoordinator,
    files: flume::Receiver<ControlMessage>,
    stop: Arc<tokio::sync::Notify>,
) {
    let mut poll = tokio::time::interval(Duration::from_millis(15));
    loop {
        tokio::select! {
            () = stop.notified() => break,
            _ = poll.tick() => {
                let _ = coord.sync_clipboard_now();
            }
            Ok(msg) = files.recv_async() => coord.send_control_message(msg).unwrap(),
            res = coord.step() => {
                if !matches!(res, Ok(None)) {
                    break;
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn copied_files_are_pulled_over_the_encrypted_session_while_keys_stay_fast() {
    // The daemon runs with a 1 ms timer too. The Windows default of 15.6 ms would slow both
    // the pacing of file data and the measurement below.
    #[cfg(target_os = "windows")]
    // SAFETY: Plain timer setting, undone when the process exits.
    unsafe {
        windows::Win32::Media::timeBeginPeriod(1);
    }
    let (id_a, sess_a, id_b, sess_b) = make_paired_sessions().await;
    let dir = std::env::temp_dir().join(format!("yestkvm-session-files-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("folder")).unwrap();
    let mut seed: u32 = 0x1357_9BDF;
    let content: Vec<u8> = (0..4 * 1024 * 1024 + 5)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            (seed >> 24) as u8
        })
        .collect();
    std::fs::write(dir.join("folder/big.bin"), &content).unwrap();

    let clip_a = Arc::new(MockClipboardProvider::new(None));
    let clip_b = Arc::new(MockClipboardProvider::new(None));
    let keys = Arc::new(Mutex::new(Vec::new()));
    let start = |sess: &Arc<HybridSession>, id, emu, clip: &Arc<MockClipboardProvider>| {
        let mut coord = SessionCoordinator::start_full(
            Arc::clone(sess),
            id,
            Box::new(MockInputCapture::new()),
            Box::new(SharedEmu(emu)),
            Box::new(MockWindowManager::default()),
            Box::new(SharedClipboard(Arc::clone(clip))),
            None,
            NetworkQuality::WifiGood,
            false,
            true,
        )
        .unwrap();
        let (tx, rx) = flume::unbounded();
        let outbox = Outbox::new(tx);
        let fetcher = FileFetcher::new(outbox.clone());
        coord.set_file_transfer(Arc::new(FileServer::new(outbox)), Arc::clone(&fetcher));
        (coord, rx, fetcher)
    };
    let (coord_a, files_a, _) = start(&sess_a, id_a, Arc::default(), &clip_a);
    let (coord_b, files_b, fetcher_b) = start(&sess_b, id_b, Arc::clone(&keys), &clip_b);
    let stop = Arc::new(tokio::sync::Notify::new());
    let task_a = tokio::spawn(run_with_files(coord_a, files_a, Arc::clone(&stop)));
    let task_b = tokio::spawn(run_with_files(coord_b, files_b, Arc::clone(&stop)));

    clip_a.set_local(Some(ClipboardPayload::Files(vec![dir.join("folder")])));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let manifest = loop {
        if let Some(ClipboardPayload::RemoteFiles(manifest)) = clip_b.snapshot() {
            break manifest;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no file list arrived"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    assert_eq!(manifest.entries[1].path, "folder/big.bin");

    let size = manifest.entries[1].size;
    let started = std::time::Instant::now();
    let paste = tokio::task::spawn_blocking(move || {
        let mut file = RemoteFile::new(fetcher_b, manifest.transfer_id, 1, size);
        let mut got = vec![0u8; size as usize + 1];
        let n = file.read_full(&mut got).expect("read remote file");
        got.truncate(n);
        got
    });

    // Type on the PC that is sending the file, the direction where file data is in the way.
    let mut waits = Vec::new();
    while !paste.is_finished() && waits.len() < 200 {
        let seen = keys.lock().unwrap().len();
        let sent = std::time::Instant::now();
        sess_a
            .send_control(ControlMessage::KeyEvent {
                scan_code: 30,
                virtual_key: 0x41,
                pressed: waits.len() % 2 == 0,
            })
            .unwrap();
        while keys.lock().unwrap().len() == seen && sent.elapsed() < Duration::from_secs(1) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        waits.push(sent.elapsed());
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    let got = paste.await.unwrap();
    let took = started.elapsed();
    assert!(got == content, "the pasted file differs");
    waits.sort();
    println!(
        "{size} bytes in {took:?}, {} keys, median {:?}, slowest {:?}",
        waits.len(),
        waits[waits.len() / 2],
        waits[waits.len() - 1]
    );
    // Around 2 ms in a release build; debug builds encrypt slowly.
    assert!(waits[waits.len() / 2] < Duration::from_millis(200));

    stop.notify_waiters();
    sess_a.close();
    sess_b.close();
    let _ = tokio::join!(task_a, task_b);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn multi_dpi_edge_transition_warps_proportionally_and_scales_deltas() {
    let (id_a, sess_a, id_b, sess_b) = make_paired_sessions().await;

    let wm_a = Arc::new(MockWindowManager::default());
    wm_a.set_monitors(vec![MonitorRect {
        id: "MON-1080P".into(),
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
        dpi_scale: DpiScale(100),
    }]);
    let wm_b = Arc::new(MockWindowManager::default());
    wm_b.set_monitors(vec![MonitorRect {
        id: "MON-4K".into(),
        x: 0,
        y: 0,
        width: 3840,
        height: 2160,
        dpi_scale: DpiScale(200),
    }]);

    let events_b = Arc::new(Mutex::new(Vec::new()));
    let mut coord_a = SessionCoordinator::start_full(
        Arc::clone(&sess_a),
        id_a,
        Box::new(MockInputCapture::new()),
        Box::new(SharedEmu(Arc::new(Mutex::new(Vec::new())))),
        Box::new(SharedWindowMgr(Arc::clone(&wm_a))),
        Box::new(MockClipboardProvider::default()),
        None,
        NetworkQuality::Ethernet,
        false,
        true,
    )
    .unwrap();

    let mut coord_b = SessionCoordinator::start_full(
        Arc::clone(&sess_b),
        id_b,
        Box::new(MockInputCapture::new()),
        Box::new(SharedEmu(Arc::clone(&events_b))),
        Box::new(SharedWindowMgr(Arc::clone(&wm_b))),
        Box::new(MockClipboardProvider::default()),
        None,
        NetworkQuality::Ethernet,
        false,
        true,
    )
    .unwrap();

    coord_a.sync_local_monitors().unwrap();
    coord_b.sync_local_monitors().unwrap();

    // Deliver MonitorTopologySync messages deterministically between peers.
    let sync_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < sync_deadline {
        if !coord_a.topology().peer_monitors(id_b).is_empty()
            && !coord_b.topology().peer_monitors(id_a).is_empty()
        {
            break;
        }
        let _ = tokio::time::timeout(Duration::from_millis(20), coord_a.step()).await;
        let _ = tokio::time::timeout(Duration::from_millis(20), coord_b.step()).await;
    }

    let known_b_mons = coord_a.topology().peer_monitors(id_b);
    assert_eq!(known_b_mons.len(), 1);
    assert_eq!(known_b_mons[0].dpi_scale, DpiScale(200));

    coord_a.add_monitor_link(MonitorLink {
        source_peer: id_a,
        source_monitor_id: "MON-1080P".into(),
        source_edge: ScreenEdge::Right,
        target_peer: id_b,
        target_monitor_id: "MON-4K".into(),
    });

    // Cross right edge at midpoint of 1080p screen -> expects 2160p midpoint warp and forwarding active.
    let (edge, transition) = coord_a
        .process_local_cursor_pos(1919, 540)
        .expect("edge transition should fire");
    assert_eq!(edge, ScreenEdge::Right);
    assert_eq!(transition.x, 1);
    assert!((transition.y - 1080).abs() <= 1);
    assert!(coord_a.is_forwarding_active());

    let events_b_ref = Arc::clone(&events_b);
    let b_task = tokio::spawn(async move {
        let _ = tokio::time::timeout(Duration::from_millis(250), async {
            loop {
                if let Ok(Some(_)) = coord_b.step().await {
                    break;
                }
            }
        })
        .await;
    });

    // Push raw delta (5, -3) on 100% host; 200% target should scale to (10, -6).
    coord_a.coalescer().push_delta(5, -3);
    tokio::time::sleep(Duration::from_millis(80)).await;
    sess_a.close();
    sess_b.close();
    let _ = b_task.await;

    let recorded = events_b_ref.lock().unwrap();
    let has_warp = recorded.iter().any(|ev| {
        matches!(
            ev,
            EmulatedInputEvent::MouseMoveAbs { x, y } if *x == 1 && (*y - 1080).abs() <= 1
        )
    });
    assert!(
        has_warp,
        "expected proportional MouseMoveAbs warp in {recorded:?}"
    );

    let has_scaled_delta = recorded
        .iter()
        .any(|ev| matches!(ev, EmulatedInputEvent::MouseMoveDelta { dx: 10, dy: -6 }));
    assert!(
        has_scaled_delta,
        "expected 2.0x DPI-scaled delta (10, -6) in {recorded:?}"
    );
}

#[tokio::test]
async fn local_ipc_serves_config_monitors_clipboard_and_manual_peer_roundtrip() {
    #[cfg(windows)]
    let endpoint = format!(r"\\.\pipe\yestkvm-test-phase1c-{}", std::process::id());
    #[cfg(not(windows))]
    let endpoint = format!("/tmp/yestkvm-test-phase1c-{}.sock", std::process::id());

    let mut server = IpcServer::bind(&endpoint).unwrap();
    let srv_task = tokio::spawn(async move {
        let mut conn = server.accept().await.unwrap();
        let mut clipboard_enabled = true;
        let peer = PeerId::from_bytes([7u8; 32]);
        for _ in 0..6 {
            let req = conn.recv::<IpcRequest>().await.unwrap();
            let resp = match req {
                IpcRequest::GetConfig => IpcResponse::Config(DaemonConfigSummary {
                    display_name: "TestNode".into(),
                    listen_port: 24800,
                    udp_port: 24801,
                    clipboard_enabled,
                    unified_alt_tab: false,
                    network_profile: "Private".into(),
                    dpi_scaling_enabled: false,
                    mouse_sensitivity_pct: 100,
                    cursor_locked: false,
                    p2p_enabled: false,
                    p2p_active: false,
                    window_streaming_enabled: false,
                    drag_to_stream_enabled: true,
                    stream_quality_preset: "balanced".into(),
                    options: Options::default(),
                }),
                IpcRequest::SetClipboardEnabled { enabled } => {
                    clipboard_enabled = enabled;
                    IpcResponse::Config(DaemonConfigSummary {
                        display_name: "TestNode".into(),
                        listen_port: 24800,
                        udp_port: 24801,
                        clipboard_enabled,
                        unified_alt_tab: false,
                        network_profile: "Private".into(),
                        dpi_scaling_enabled: false,
                        mouse_sensitivity_pct: 100,
                        cursor_locked: false,
                        p2p_enabled: false,
                        p2p_active: false,
                        window_streaming_enabled: false,
                        drag_to_stream_enabled: true,
                        stream_quality_preset: "balanced".into(),
                        options: Options::default(),
                    })
                }
                IpcRequest::ListMonitors => IpcResponse::Monitors {
                    monitors: vec![PeerMonitorItem {
                        peer_id: peer,
                        monitor: MonitorRect {
                            id: "DISPLAY1".into(),
                            x: 0,
                            y: 0,
                            width: 1920,
                            height: 1080,
                            dpi_scale: DpiScale(100),
                        },
                    }],
                    links: vec![],
                },
                IpcRequest::SetMonitorLink { .. } => IpcResponse::Ok {
                    message: "monitor link updated".into(),
                },
                IpcRequest::AddManualPeer { endpoint } => IpcResponse::Ok {
                    message: format!("added {endpoint}"),
                },
                IpcRequest::UnpairPeer { peer_id } => IpcResponse::Ok {
                    message: format!("unpaired {}", peer_id.short_hex()),
                },
                other => IpcResponse::Error(format!("unexpected: {other:?}")),
            };
            conn.send(&resp).await.unwrap();
        }
    });

    tokio::time::sleep(Duration::from_millis(25)).await;
    let mut client = IpcClient::connect(&endpoint).await.unwrap();

    let IpcResponse::Config(cfg) = client.request(&IpcRequest::GetConfig).await.unwrap() else {
        panic!("expected Config response");
    };
    assert!(cfg.clipboard_enabled);

    let IpcResponse::Config(toggled) = client
        .request(&IpcRequest::SetClipboardEnabled { enabled: false })
        .await
        .unwrap()
    else {
        panic!("expected updated Config");
    };
    assert!(!toggled.clipboard_enabled);

    let IpcResponse::Monitors { monitors, .. } =
        client.request(&IpcRequest::ListMonitors).await.unwrap()
    else {
        panic!("expected Monitors");
    };
    assert_eq!(monitors[0].monitor.id, "DISPLAY1");

    let peer_a = PeerId::from_bytes([1u8; 32]);
    let peer_b = PeerId::from_bytes([2u8; 32]);
    assert_eq!(
        client
            .request(&IpcRequest::SetMonitorLink {
                source_peer: peer_a,
                source_monitor_id: "DISPLAY1".into(),
                source_edge: ScreenEdge::Right,
                target_peer: peer_b,
                target_monitor_id: "DISPLAY2".into(),
            })
            .await
            .unwrap(),
        IpcResponse::Ok {
            message: "monitor link updated".into()
        }
    );

    assert_eq!(
        client
            .request(&IpcRequest::AddManualPeer {
                endpoint: "192.168.1.99:24800".into()
            })
            .await
            .unwrap(),
        IpcResponse::Ok {
            message: "added 192.168.1.99:24800".into()
        }
    );

    assert_eq!(
        client
            .request(&IpcRequest::UnpairPeer { peer_id: peer_b })
            .await
            .unwrap(),
        IpcResponse::Ok {
            message: "unpaired 02020202".into()
        }
    );

    srv_task.await.unwrap();
}

#[test]
fn macos_phase2_readiness_enforces_accessibility_first_and_electron_retry() {
    let perms = MacosPermissions {
        accessibility_granted: true,
        input_monitoring_granted: true,
        screen_recording_granted: false,
    };
    assert!(perms.can_enumerate_windows_without_screen_recording());
    assert!(perms.can_capture_global_input());

    let focus = MacosElectronRetryPolicy::run_focus_retry(MACOS_ELECTRON_MAX_ATTEMPTS, |attempt| {
        if attempt == 2 {
            MacosAttemptResult::Raised
        } else {
            MacosAttemptResult::NotReady
        }
    });
    assert_eq!(focus, MacosFocusOutcome::Focused { attempts: 2 });
    assert_eq!(
        MacosShortcutMode::default(),
        MacosShortcutMode::OptionTabDefault
    );
    assert_eq!(
        evaluate_secure_input(true),
        SecureInputDecision::PauseForwarding
    );
}

#[test]
fn release_packaging_manifests_are_valid_and_pre_signpath_safe() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = manifest_dir.parent().unwrap().parent().unwrap();

    let scoop_raw = std::fs::read_to_string(root.join("packaging/scoop/yestkvm.json")).unwrap();
    let scoop: serde_json::Value = serde_json::from_str(&scoop_raw).unwrap();
    assert_eq!(scoop["license"], "GPL-3.0-or-later");
    let bins = scoop["bin"].as_array().unwrap();
    assert_eq!(bins.len(), 1);
    assert!(bins.iter().any(|v| v == "yestkvm.exe"));

    let inno = std::fs::read_to_string(root.join("packaging/inno/yestkvm.iss")).unwrap();
    assert!(inno.contains("PrivilegesRequired=lowest"));
    let id = "{44ED82D9-961A-4EF1-AD76-C2F6F73B12C5}";
    assert!(inno.contains(&format!("\"{{{id}\"")));
    let winget = root.join("packaging/winget/billy-a.YestKVM.installer.yaml");
    let winget = std::fs::read_to_string(winget).unwrap();
    assert!(winget.contains(&format!("ProductCode: \"{id}_is1\"")));

    let info_plist = std::fs::read_to_string(root.join("packaging/macos/Info.plist")).unwrap();
    assert!(info_plist.contains("<string>yestkvm</string>"));
    assert!(info_plist.contains("_yestkvm._tcp"));
    assert!(!info_plist.contains("NSScreenCaptureUsageDescription"));

    let cask = std::fs::read_to_string(root.join("packaging/homebrew/yestkvm.rb")).unwrap();
    assert!(cask.contains("xattr -cr"));

    for rel in [
        ".github/workflows/release.yml",
        "packaging/winget/billy-a.YestKVM.yaml",
        "packaging/winget/billy-a.YestKVM.installer.yaml",
        "packaging/winget/billy-a.YestKVM.locale.en-US.yaml",
        "packaging/macos/Entitlements.plist",
    ] {
        let content = std::fs::read_to_string(root.join(rel))
            .unwrap_or_else(|e| panic!("missing or unreadable {rel}: {e}"));
        assert!(!content.trim().is_empty(), "{rel} should not be empty");
        assert!(
            !content.contains("uiAccess=\"true\""),
            "{rel} must stay pre-SignPath safe"
        );
    }

    for doc in ["docs/SIGNPATH_CHECKLIST.md", "docs/RELEASE_GUIDE.md"] {
        let content = std::fs::read_to_string(root.join(doc))
            .unwrap_or_else(|e| panic!("missing or unreadable {doc}: {e}"));
        assert!(!content.trim().is_empty(), "{doc} should not be empty");
    }
}

#[tokio::test]
async fn setup_center_ipc_roundtrips_state_connect_pairing_and_disconnect() {
    #[cfg(windows)]
    let endpoint = format!(r"\\.\pipe\yestkvm-test-setup-{}", std::process::id());
    #[cfg(not(windows))]
    let endpoint = format!("/tmp/yestkvm-test-setup-{}.sock", std::process::id());

    let local_peer = PeerId::from_bytes([1u8; 32]);
    let remote_peer = PeerId::from_bytes([2u8; 32]);
    let mut server = IpcServer::bind(&endpoint).unwrap();
    let srv_task = tokio::spawn(async move {
        let mut conn = server.accept().await.unwrap();
        let mut status = "Ready. Pick a PC".to_string();
        let mut pending = Some(PendingPairingInfo {
            peer_id: remote_peer,
            display_name: "LAPTOP-B".into(),
            tofu_code: "482-910".into(),
            incoming: true,
            confirmed: false,
        });

        for _ in 0..4 {
            let req = conn.recv::<IpcRequest>().await.unwrap();
            let resp = match req {
                IpcRequest::GetSetupState => {
                    IpcResponse::SetupState(Box::new(SetupStateSnapshot {
                        local_peer_id: local_peer,
                        display_name: "DESKTOP-A".into(),
                        local_addresses: vec!["192.168.1.42".into()],
                        listen_port: 24800,
                        udp_port: 24801,
                        network_profile: "Private".into(),
                        clipboard_enabled: true,
                        unified_alt_tab: false,
                        dpi_scaling_enabled: false,
                        mouse_sensitivity_pct: 100,
                        cursor_locked: false,
                        connection_status: status.clone(),
                        connected_peer: None,
                        connected_peers: Vec::new(),
                        local_devices: Default::default(),
                        pending_pairing: pending.clone(),
                        discovered_peers: vec![DiscoveredPeerItem {
                            peer_id: remote_peer,
                            display_name: "LAPTOP-B".into(),
                            endpoint: "192.168.1.50:24800".into(),
                        }],
                        paired_peers: vec![],
                        monitors: vec![],
                        links: vec![],
                        last_error: None,
                        diagnostics: DiagnosticsSnapshot::default(),
                        p2p_local_supported: false,
                        p2p_remote_supported: false,
                        p2p_enabled: false,
                        p2p_active: false,
                        p2p_connecting: false,
                        p2p_status_text: String::new(),
                        window_streaming_enabled: false,
                        drag_to_stream_enabled: true,
                        stream_quality_preset: "balanced".into(),
                        options: Options::default(),
                        stream_capability_text: String::new(),
                        stream_hw_encoder: false,
                        active_streams: vec![],
                        vdd_installed: false,
                        vdd_status_text: String::new(),
                        vdd_state: Default::default(),
                        display_outputs: vec![],
                    }))
                }
                IpcRequest::ConnectPeer { endpoint } => {
                    status = format!("Connecting to {endpoint}...");
                    IpcResponse::Ok {
                        message: format!("Connecting to {endpoint}..."),
                    }
                }
                IpcRequest::RespondPairing { peer_id, approve } => {
                    assert_eq!(peer_id, remote_peer);
                    pending = None;
                    status = if approve {
                        "Connected to LAPTOP-B".into()
                    } else {
                        "Rejected".into()
                    };
                    IpcResponse::Ok {
                        message: "Pairing approved".into(),
                    }
                }
                IpcRequest::DisconnectPeer { .. } => {
                    status = "Ready. Pick a PC".into();
                    IpcResponse::Ok {
                        message: "Disconnecting active session...".into(),
                    }
                }
                other => IpcResponse::Error(format!("unexpected request: {other:?}")),
            };
            conn.send(&resp).await.unwrap();
        }
    });

    tokio::time::sleep(Duration::from_millis(25)).await;
    let mut client = IpcClient::connect(&endpoint).await.unwrap();

    let IpcResponse::SetupState(snap) = client.request(&IpcRequest::GetSetupState).await.unwrap()
    else {
        panic!("expected SetupState");
    };
    assert_eq!(snap.display_name, "DESKTOP-A");
    assert_eq!(snap.local_addresses, vec!["192.168.1.42"]);
    assert_eq!(snap.discovered_peers.len(), 1);
    assert_eq!(snap.pending_pairing.unwrap().tofu_code, "482-910");

    assert_eq!(
        client
            .request(&IpcRequest::ConnectPeer {
                endpoint: "192.168.1.50:24800".into()
            })
            .await
            .unwrap(),
        IpcResponse::Ok {
            message: "Connecting to 192.168.1.50:24800...".into()
        }
    );

    assert_eq!(
        client
            .request(&IpcRequest::RespondPairing {
                peer_id: remote_peer,
                approve: true
            })
            .await
            .unwrap(),
        IpcResponse::Ok {
            message: "Pairing approved".into()
        }
    );

    assert_eq!(
        client
            .request(&IpcRequest::DisconnectPeer { peer_id: None })
            .await
            .unwrap(),
        IpcResponse::Ok {
            message: "Disconnecting active session...".into()
        }
    );

    srv_task.await.unwrap();
}

#[tokio::test]
async fn reciprocal_edge_sync_return_edge_and_ping_rtt_work_over_loopback() {
    let (id_a, sess_a, id_b, sess_b) = make_paired_sessions().await;

    let wm_a = Arc::new(MockWindowManager::new(vec![WindowInfo {
        peer_id: id_a,
        peer_name: "PC-1".into(),
        window_id: WindowId(10),
        app_name: "Editor".into(),
        title: "main.rs".into(),
        icon_hash: None,
        thumbnail_hash: None,
        is_elevated: false,
        last_active_ms: 100,
    }]));
    wm_a.set_monitors(vec![MonitorRect {
        id: "M1".into(),
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
        dpi_scale: DpiScale(100),
    }]);
    wm_a.set_window_center(WindowId(10), (500, 300));

    let wm_b = Arc::new(MockWindowManager::new(vec![WindowInfo {
        peer_id: id_b,
        peer_name: "PC-2".into(),
        window_id: WindowId(20),
        app_name: "Browser".into(),
        title: "Docs".into(),
        icon_hash: None,
        thumbnail_hash: None,
        is_elevated: false,
        last_active_ms: 200,
    }]));
    wm_b.set_monitors(vec![MonitorRect {
        id: "M2".into(),
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
        dpi_scale: DpiScale(100),
    }]);
    wm_b.set_window_center(WindowId(20), (800, 400));

    let mut coord_a = SessionCoordinator::start_full(
        Arc::clone(&sess_a),
        id_a,
        Box::new(MockInputCapture::new()),
        Box::new(SharedEmu(Arc::new(Mutex::new(Vec::new())))),
        Box::new(SharedWindowMgr(Arc::clone(&wm_a))),
        Box::new(MockClipboardProvider::default()),
        None,
        NetworkQuality::Ethernet,
        false,
        true,
    )
    .unwrap();
    let mut coord_b = SessionCoordinator::start_full(
        Arc::clone(&sess_b),
        id_b,
        Box::new(MockInputCapture::new()),
        Box::new(SharedEmu(Arc::new(Mutex::new(Vec::new())))),
        Box::new(SharedWindowMgr(Arc::clone(&wm_b))),
        Box::new(MockClipboardProvider::default()),
        None,
        NetworkQuality::Ethernet,
        false,
        true,
    )
    .unwrap();
    coord_b.set_return_grace(Duration::ZERO);

    coord_a.sync_local_monitors().unwrap();
    coord_b.sync_local_monitors().unwrap();
    let sync_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < sync_deadline {
        if !coord_a.topology().peer_monitors(id_b).is_empty()
            && !coord_b.topology().peer_monitors(id_a).is_empty()
        {
            break;
        }
        let _ = tokio::time::timeout(Duration::from_millis(20), coord_a.step()).await;
        let _ = tokio::time::timeout(Duration::from_millis(20), coord_b.step()).await;
    }

    // 1. Linking Right on PC-1 automatically replicates opposite Left link on PC-2.
    coord_a.set_monitor_link_and_sync(MonitorLink {
        source_peer: id_a,
        source_monitor_id: "M1".into(),
        source_edge: ScreenEdge::Right,
        target_peer: id_b,
        target_monitor_id: "M2".into(),
    });
    let link_deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while tokio::time::Instant::now() < link_deadline && coord_b.topology().links().len() < 2 {
        let _ = tokio::time::timeout(Duration::from_millis(20), coord_a.step()).await;
        let _ = tokio::time::timeout(Duration::from_millis(20), coord_b.step()).await;
    }
    assert_eq!(coord_b.topology().links().len(), 2);

    // 2. Live Ping/Pong populates RTT and TCP telemetry over loopback.
    coord_a.probe_latency();
    let rtt_deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while tokio::time::Instant::now() < rtt_deadline && sess_a.metrics_snapshot().rtt_us == 0 {
        let _ = tokio::time::timeout(Duration::from_millis(20), coord_a.step()).await;
        let _ = tokio::time::timeout(Duration::from_millis(20), coord_b.step()).await;
    }
    let metrics = sess_a.metrics_snapshot();
    assert!(metrics.rtt_us > 0, "expected Pong to populate rtt_us");
    assert!(metrics.tcp_tx_messages > 0);

    // 3. Alt+Tab focus handoff to PC-2 activates remote control on PC-2 and forwarding on PC-1,
    // and focusing a local PC-1 window restores local control cleanly.
    coord_a.focus_window_via_ipc(id_b, WindowId(20));
    let focus_deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while tokio::time::Instant::now() < focus_deadline && !coord_b.is_remote_controlling_us() {
        let _ = tokio::time::timeout(Duration::from_millis(20), coord_a.step()).await;
        let _ = tokio::time::timeout(Duration::from_millis(20), coord_b.step()).await;
    }
    assert!(coord_a.is_forwarding_active());
    assert!(coord_b.is_remote_controlling_us());

    // 4. Moving cursor outward on PC-2's Left edge emits ScreenEdgeReturn back to PC-1!
    wm_b.set_cursor_pos(Some((0, 540)));
    coord_a.coalescer().push_delta(-8, 0);
    let ret_deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while tokio::time::Instant::now() < ret_deadline && coord_a.is_forwarding_active() {
        let _ = tokio::time::timeout(Duration::from_millis(20), coord_a.step()).await;
        let _ = tokio::time::timeout(Duration::from_millis(20), coord_b.step()).await;
    }
    assert!(!coord_a.is_forwarding_active());
    assert!(!coord_b.is_remote_controlling_us());

    // 5. Re-focusing remote window then switching back to local window disarms edge bounce cleanly.
    coord_a.focus_window_via_ipc(id_b, WindowId(20));
    assert!(coord_a.is_forwarding_active());
    coord_a.focus_window_via_ipc(id_a, WindowId(10));
    assert!(!coord_a.is_forwarding_active());
    assert!(!coord_a.edge_detector_mut().is_armed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_mouse_button_blocks_accidental_edge_switch_and_releases_on_disconnect() {
    let (id_a, sess_a, id_b, sess_b) = make_paired_sessions().await;
    let wm_a = Arc::new(MockWindowManager::default());
    let wm_b = Arc::new(MockWindowManager::default());
    let emitted_b = Arc::new(Mutex::new(Vec::<EmulatedInputEvent>::new()));

    let (cap_tx_a, cap_rx_a) = flume::unbounded();
    let mut coord_a = SessionCoordinator::start_full(
        Arc::clone(&sess_a),
        id_a,
        Box::new(ChannelCapture { rx: Some(cap_rx_a) }),
        Box::new(SharedEmu(Arc::new(Mutex::new(Vec::new())))),
        Box::new(SharedWindowMgr(Arc::clone(&wm_a))),
        Box::new(MockClipboardProvider::default()),
        None,
        NetworkQuality::Ethernet,
        false,
        true,
    )
    .unwrap();
    let mut coord_b = SessionCoordinator::start_full(
        Arc::clone(&sess_b),
        id_b,
        Box::new(MockInputCapture::new()),
        Box::new(SharedEmu(Arc::clone(&emitted_b))),
        Box::new(SharedWindowMgr(Arc::clone(&wm_b))),
        Box::new(MockClipboardProvider::default()),
        None,
        NetworkQuality::Ethernet,
        false,
        true,
    )
    .unwrap();
    coord_b.set_return_grace(Duration::ZERO);

    let mon_a = MonitorRect {
        id: "M1".into(),
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
        dpi_scale: DpiScale(100),
    };
    let mon_b = MonitorRect {
        id: "M2".into(),
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
        dpi_scale: DpiScale(100),
    };
    coord_a
        .topology_mut()
        .set_peer_monitors(id_a, vec![mon_a.clone()]);
    coord_a
        .topology_mut()
        .set_peer_monitors(id_b, vec![mon_b.clone()]);
    coord_b.topology_mut().set_peer_monitors(id_a, vec![mon_a]);
    coord_b.topology_mut().set_peer_monitors(id_b, vec![mon_b]);
    coord_a.set_monitor_link_and_sync(MonitorLink {
        source_peer: id_a,
        source_monitor_id: "M1".into(),
        source_edge: ScreenEdge::Right,
        target_peer: id_b,
        target_monitor_id: "M2".into(),
    });
    for _ in 0..10 {
        let _ = tokio::time::timeout(Duration::from_millis(20), coord_a.step()).await;
        let _ = tokio::time::timeout(Duration::from_millis(20), coord_b.step()).await;
        if coord_b.topology().links().len() >= 2 {
            break;
        }
    }

    // (a) Held physical mouse button must prevent accidental transition across edge.
    wm_a.set_mouse_button_held(true);
    assert!(coord_a.process_local_cursor_pos(1919, 540).is_none());
    assert!(!coord_a.is_forwarding_active());

    // (b) Releasing mouse button allows clean transition.
    wm_a.set_mouse_button_held(false);
    assert!(coord_a.process_local_cursor_pos(1919, 540).is_some());
    assert!(coord_a.is_forwarding_active());

    // (c) Forward held MouseButton 1 press to peer B.
    cap_tx_a
        .send(CapturedInputEvent::MouseButton {
            button: 1,
            pressed: true,
        })
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while tokio::time::Instant::now() < deadline {
        let _ = tokio::time::timeout(Duration::from_millis(20), coord_a.step()).await;
        let _ = tokio::time::timeout(Duration::from_millis(20), coord_b.step()).await;
        if emitted_b
            .lock()
            .unwrap()
            .contains(&EmulatedInputEvent::MouseButton {
                button: 1,
                pressed: true,
            })
        {
            break;
        }
    }
    assert!(coord_b.is_remote_controlling_us());

    // (d) Held inbound mouse button on B must block accidental return-edge trigger mid-drag.
    wm_b.set_cursor_pos(Some((0, 540)));
    coord_a.coalescer().push_delta(-10, 0);
    for _ in 0..6 {
        let _ = tokio::time::timeout(Duration::from_millis(20), coord_a.step()).await;
        let _ = tokio::time::timeout(Duration::from_millis(20), coord_b.step()).await;
    }
    assert!(
        coord_b.is_remote_controlling_us(),
        "return edge must not fire while mouse button is held"
    );

    // Forcing forwarding off on A sends Button 1 release + ScreenEdgeLeave cleanly.
    coord_a.set_forwarding_active(false);
    let rel_deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while tokio::time::Instant::now() < rel_deadline {
        let _ = tokio::time::timeout(Duration::from_millis(20), coord_a.step()).await;
        let _ = tokio::time::timeout(Duration::from_millis(20), coord_b.step()).await;
        if !coord_b.is_remote_controlling_us()
            && emitted_b
                .lock()
                .unwrap()
                .contains(&EmulatedInputEvent::MouseButton {
                    button: 1,
                    pressed: false,
                })
        {
            break;
        }
    }
    assert!(!coord_b.is_remote_controlling_us());
    assert!(
        emitted_b
            .lock()
            .unwrap()
            .contains(&EmulatedInputEvent::MouseButton {
                button: 1,
                pressed: false,
            })
    );

    // Dropping SessionCoordinator while inbound Button 2 is held also releases Button 2 locally.
    sess_a
        .send_control(ControlMessage::ScreenEdgeEnter { x: 1, y: 540 })
        .unwrap();
    sess_a
        .send_control(kvm_proto::ControlMessage::MouseButton {
            button: 2,
            pressed: true,
        })
        .unwrap();
    let d2 = tokio::time::Instant::now() + Duration::from_secs(1);
    while tokio::time::Instant::now() < d2 {
        let _ = tokio::time::timeout(Duration::from_millis(20), coord_b.step()).await;
        if emitted_b
            .lock()
            .unwrap()
            .contains(&EmulatedInputEvent::MouseButton {
                button: 2,
                pressed: true,
            })
        {
            break;
        }
    }
    drop(coord_b);
    assert!(
        emitted_b
            .lock()
            .unwrap()
            .contains(&EmulatedInputEvent::MouseButton {
                button: 2,
                pressed: false,
            })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cursor_lock_pauses_edge_transitions_until_unlocked() {
    let (id_a, sess_a, id_b, sess_b) = make_paired_sessions().await;
    let mut coord_a = SessionCoordinator::start_full(
        Arc::clone(&sess_a),
        id_a,
        Box::new(MockInputCapture::new()),
        Box::new(SharedEmu(Arc::new(Mutex::new(Vec::new())))),
        Box::new(MockWindowManager::default()),
        Box::new(MockClipboardProvider::default()),
        None,
        NetworkQuality::Ethernet,
        false,
        true,
    )
    .unwrap();
    let mut coord_b = SessionCoordinator::start_full(
        Arc::clone(&sess_b),
        id_b,
        Box::new(MockInputCapture::new()),
        Box::new(SharedEmu(Arc::new(Mutex::new(Vec::new())))),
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
            id: "M1".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            dpi_scale: DpiScale(100),
        }],
    );
    coord_a.topology_mut().set_peer_monitors(
        id_b,
        vec![MonitorRect {
            id: "M2".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            dpi_scale: DpiScale(100),
        }],
    );
    coord_a.add_monitor_link(MonitorLink {
        source_peer: id_a,
        source_monitor_id: "M1".into(),
        source_edge: ScreenEdge::Right,
        target_peer: id_b,
        target_monitor_id: "M2".into(),
    });

    coord_a.set_cursor_locked(true);
    assert!(coord_a.is_cursor_locked());
    assert_eq!(
        coord_a.diagnostics_snapshot("Target").input_state,
        "Local PC (Cursor Locked)"
    );
    assert!(coord_a.process_local_cursor_pos(1919, 540).is_none());
    assert!(!coord_a.is_forwarding_active());

    coord_a.set_cursor_locked(false);
    assert!(!coord_a.is_cursor_locked());
    assert!(coord_a.process_local_cursor_pos(1919, 540).is_some());
    assert!(coord_a.is_forwarding_active());
    let d1 = tokio::time::Instant::now() + Duration::from_secs(1);
    while tokio::time::Instant::now() < d1 && !coord_b.is_remote_controlling_us() {
        let _ = tokio::time::timeout(Duration::from_millis(20), coord_b.step()).await;
    }
    assert!(coord_b.is_remote_controlling_us());

    // Enabling cursor lock while controlling remote PC leaves remote cleanly.
    coord_a.set_cursor_locked(true);
    assert!(!coord_a.is_forwarding_active());
    let d2 = tokio::time::Instant::now() + Duration::from_secs(1);
    while tokio::time::Instant::now() < d2 && coord_b.is_remote_controlling_us() {
        let _ = tokio::time::timeout(Duration::from_millis(20), coord_b.step()).await;
    }
    assert!(!coord_b.is_remote_controlling_us());
}

/// Moves the mock cursor the way Windows would, on a 1920x1080 monitor with another one, the
/// virtual one, at its bottom right corner.
/// Another program is slow to look at keys and clicks, and less so at the wheel. The left button
/// drags a window.
#[derive(Clone)]
struct CursorEmu(Arc<MockWindowManager>);

impl InputEmulation for CursorEmu {
    fn emit(&mut self, event: EmulatedInputEvent) -> Result<(), EmulationError> {
        let (x, y) = self.0.cursor_pos().unwrap_or((960, 540));
        let next = match event {
            EmulatedInputEvent::MouseMoveAbs { x, y } => (x, y),
            EmulatedInputEvent::MouseMoveDelta { dx, dy } => (x + dx, y + dy),
            EmulatedInputEvent::Key { .. } => {
                std::thread::sleep(Duration::from_millis(40));
                return Ok(());
            }
            EmulatedInputEvent::MouseButton { button, pressed } => {
                // Windows counts the button as up before it is done with the click.
                press(&self.0, button, pressed);
                std::thread::sleep(Duration::from_millis(20));
                return Ok(());
            }
            EmulatedInputEvent::MouseWheel { .. } => {
                std::thread::sleep(Duration::from_millis(1));
                return Ok(());
            }
        };
        self.0.set_cursor_pos(Some(if on_virtual_monitor(next) {
            next
        } else {
            (next.0.clamp(0, 1919), next.1.clamp(0, 1079))
        }));
        Ok(())
    }

    fn release_modifiers(&mut self, _held: &[kvm_core::ModifierKey]) -> Result<(), EmulationError> {
        Ok(())
    }
}

fn press(wm: &MockWindowManager, button: u8, pressed: bool) {
    wm.set_mouse_button_held(pressed);
    if button == 1 {
        wm.set_dragged_window(pressed.then_some(WindowId(55)));
    }
}

/// Counts how often the cursor was put somewhere on the real monitor instead of moved. On the
/// virtual one the viewer of an app puts it.
struct CountPlaced(QueuedEmulation, Arc<AtomicU32>);

fn on_virtual_monitor((x, y): (i32, i32)) -> bool {
    x >= 1920 && y >= 1080
}

impl InputEmulation for CountPlaced {
    fn emit(&mut self, event: EmulatedInputEvent) -> Result<(), EmulationError> {
        if matches!(event, EmulatedInputEvent::MouseMoveAbs { x, y } if !on_virtual_monitor((x, y)))
        {
            self.1.fetch_add(1, Ordering::Relaxed);
        }
        self.0.emit(event)
    }

    fn release_modifiers(&mut self, held: &[kvm_core::ModifierKey]) -> Result<(), EmulationError> {
        self.0.release_modifiers(held)
    }

    fn mouse_pending(&self) -> bool {
        self.0.mouse_pending()
    }

    fn before_next(&mut self, work: Box<dyn FnOnce() + Send>) {
        self.0.before_next(work);
    }
}

/// PC-1 on the left, PC-2 on the right, one monitor each.
async fn linked_pair() -> (
    SessionCoordinator,
    Arc<MockWindowManager>,
    SessionCoordinator,
    Arc<MockWindowManager>,
) {
    let ([coord_a, coord_b], [wm_a, wm_b], _) = link(make_paired_sessions().await);
    (coord_a, wm_a, coord_b, wm_b)
}

fn link(
    (id_a, sess_a, id_b, sess_b): Sessions,
) -> (
    [SessionCoordinator; 2],
    [Arc<MockWindowManager>; 2],
    [Arc<AtomicU32>; 2],
) {
    let monitor = |id: &str| MonitorRect {
        id: id.into(),
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
        dpi_scale: DpiScale(100),
    };
    let start = |sess, id, wm: &Arc<MockWindowManager>, placed: &Arc<AtomicU32>| {
        let emulation = CursorEmu(Arc::clone(wm));
        let queued = QueuedEmulation::new(
            Box::new(emulation.clone()),
            Box::new(emulation),
            MouseJobs::default(),
        );
        let mut coord = SessionCoordinator::start_full(
            sess,
            id,
            Box::new(MockInputCapture::new()),
            Box::new(CountPlaced(queued, Arc::clone(placed))),
            Box::new(SharedWindowMgr(Arc::clone(wm))),
            Box::new(MockClipboardProvider::default()),
            None,
            NetworkQuality::Ethernet,
            false,
            true,
        )
        .unwrap();
        coord.set_return_grace(Duration::ZERO);
        let topology = coord.topology_mut();
        topology.set_peer_monitors(id_a, vec![monitor("M1")]);
        topology.set_peer_monitors(id_b, vec![monitor("M2")]);
        for (from, from_id, edge, to, to_id) in [
            (id_a, "M1", ScreenEdge::Right, id_b, "M2"),
            (id_b, "M2", ScreenEdge::Left, id_a, "M1"),
        ] {
            topology.add_link(MonitorLink {
                source_peer: from,
                source_monitor_id: from_id.into(),
                source_edge: edge,
                target_peer: to,
                target_monitor_id: to_id.into(),
            });
        }
        coord
    };
    let wms: [Arc<MockWindowManager>; 2] = std::array::from_fn(|_| Arc::default());
    let placed: [Arc<AtomicU32>; 2] = std::array::from_fn(|_| Arc::default());
    let coord_a = start(sess_a, id_a, &wms[0], &placed[0]);
    let coord_b = start(sess_b, id_b, &wms[1], &placed[1]);
    ([coord_a, coord_b], wms, placed)
}

async fn step_for(coord: &mut SessionCoordinator, rounds: usize) {
    for _ in 0..rounds {
        let _ = tokio::time::timeout(Duration::from_millis(15), coord.step()).await;
        if !coord.is_forwarding_active() {
            let _ = coord.watch_cursor();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn movement_sent_before_the_return_arrives_does_not_take_over_the_other_pc() {
    let (mut coord_a, _wm_a, mut coord_b, wm_b) = linked_pair().await;

    assert!(coord_a.process_local_cursor_pos(1919, 540).is_some());
    step_for(&mut coord_b, 4).await;
    assert!(coord_b.is_remote_controlling_us());

    // The mouse goes back over the left edge of PC-2 while PC-1 is busy closing a stream, so
    // PC-1 keeps sending movement for a while after PC-2 has handed the cursor back.
    for _ in 0..12 {
        coord_a.coalescer().push_delta(-400, -20);
        step_for(&mut coord_b, 2).await;
    }
    assert!(
        !coord_b.is_forwarding_active(),
        "PC-2 must not start controlling PC-1 with PC-1's own mouse"
    );

    step_for(&mut coord_a, 8).await;
    step_for(&mut coord_b, 8).await;
    assert!(!coord_a.is_forwarding_active());
    assert!(!coord_a.is_remote_controlling_us());

    // The mouse can cross again.
    let _ = coord_a.process_local_cursor_pos(960, 540);
    assert!(coord_a.process_local_cursor_pos(1919, 540).is_some());
    step_for(&mut coord_b, 4).await;
    let (before, _) = wm_b.cursor_pos().unwrap();
    coord_a.coalescer().push_delta(200, 0);
    step_for(&mut coord_b, 4).await;
    assert!(coord_b.is_remote_controlling_us());
    assert_eq!(wm_b.cursor_pos().unwrap().0, before + 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switching_away_while_controlled_does_not_block_the_edge_afterwards() {
    let (mut coord_a, _wm_a, mut coord_b, _wm_b) = linked_pair().await;
    let (id_a, id_b) = (
        coord_a.switcher().local_peer_id(),
        coord_b.switcher().local_peer_id(),
    );

    assert!(coord_b.process_local_cursor_pos(0, 540).is_some());
    step_for(&mut coord_a, 4).await;
    assert!(coord_a.is_remote_controlling_us());

    // Someone at PC-1 switches to a window on PC-2, then back to one here.
    coord_a.focus_window_via_ipc(id_b, WindowId(20));
    step_for(&mut coord_b, 4).await;
    coord_a.focus_window_via_ipc(id_a, WindowId(10));
    step_for(&mut coord_b, 4).await;

    assert!(!coord_a.is_remote_controlling_us());
    let _ = coord_a.process_local_cursor_pos(960, 540);
    assert!(coord_a.process_local_cursor_pos(1919, 540).is_some());
}

#[tokio::test]
async fn a_disconnect_by_the_user_reaches_the_other_pc() {
    let (coord_a, _wm_a, mut coord_b, _wm_b) = linked_pair().await;
    let (tx, rx) = flume::unbounded();
    coord_b.set_p2p_event_sender(tx);

    coord_a
        .send_control_message(kvm_proto::ControlMessage::SessionEnd)
        .unwrap();
    step_for(&mut coord_b, 6).await;

    assert!(
        rx.drain()
            .any(|msg| msg == kvm_proto::ControlMessage::SessionEnd)
    );
    coord_a.close_session();
}

#[tokio::test]
async fn a_disconnect_still_counts_when_the_connection_closes_first() {
    let (coord_a, _wm_a, mut coord_b, _wm_b) = linked_pair().await;
    assert!(!coord_b.ended_by_peer());

    // PC B is busy and handles nothing until the connection is already gone.
    coord_a
        .send_control_message(kvm_proto::ControlMessage::SessionEnd)
        .unwrap();
    tokio::time::sleep(Duration::from_millis(250)).await;
    coord_a.close_session();
    tokio::time::sleep(Duration::from_millis(250)).await;

    assert!(coord_b.ended_by_peer());
}

#[tokio::test]
async fn a_lost_connection_is_not_a_disconnect_by_the_user() {
    let (coord_a, _wm_a, mut coord_b, _wm_b) = linked_pair().await;
    coord_a.close_session();
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(!coord_b.ended_by_peer());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_switch_hotkey_moves_control_over_and_back_without_moving_the_cursors() {
    let (mut coord_a, wm_a, mut coord_b, wm_b) = linked_pair().await;
    wm_a.set_cursor_pos(Some((300, 200)));
    wm_b.set_cursor_pos(Some((700, 800)));

    // The first time PC-2 has no earlier place, so its cursor starts in the middle.
    coord_a.switch_pc();
    step_for(&mut coord_b, 4).await;
    assert!(coord_a.is_forwarding_active() && coord_b.is_remote_controlling_us());
    assert_eq!(wm_a.cursor_pos(), Some((1919, 810)), "parked");
    assert_eq!(wm_a.cursor_cover(), Some((1919, 810)), "and hidden");
    assert_eq!(wm_b.cursor_pos(), Some((960, 540)));
    assert_eq!(wm_b.cursor_cover(), None);

    coord_a.coalescer().push_delta(-40, 60);
    step_for(&mut coord_b, 4).await;
    coord_a.switch_pc();
    step_for(&mut coord_b, 4).await;
    assert!(!coord_a.is_forwarding_active() && !coord_b.is_remote_controlling_us());
    assert_eq!(wm_a.cursor_pos(), Some((300, 200)));
    assert_eq!(wm_b.cursor_pos(), Some((1919, 810)), "parked");
    assert_eq!(wm_a.cursor_cover(), None);
    assert_eq!(wm_b.cursor_cover(), Some((1919, 810)), "and hidden");

    coord_a.switch_pc();
    step_for(&mut coord_b, 4).await;
    assert_eq!(wm_b.cursor_pos(), Some((920, 600)), "where it was left");

    // From PC-2's own keyboard the hotkey takes over PC-1 instead.
    coord_b.switch_pc();
    step_for(&mut coord_a, 4).await;
    assert!(coord_b.is_forwarding_active() && coord_a.is_remote_controlling_us());
    assert!(!coord_a.is_forwarding_active() && !coord_b.is_remote_controlling_us());

    // The lock keeps the mouse here.
    coord_b.set_cursor_locked(true);
    coord_b.switch_pc();
    assert!(!coord_b.is_forwarding_active());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cursor_waiting_at_the_linked_edge_stays_there() {
    // PC-2 is to the right of PC-1, whose cursor waits at that edge.
    let (mut coord_a, wm_a, mut coord_b, wm_b) = linked_pair().await;
    let place = (1919, 810);

    // Left there by the last connection.
    wm_a.set_cursor_pos(Some(place));
    step_for(&mut coord_a, 2).await;
    assert!(!coord_a.is_forwarding_active(), "on connect");

    wm_b.set_cursor_pos(Some((700, 800)));
    coord_b.switch_pc();
    step_for(&mut coord_a, 4).await;
    coord_b.switch_pc();
    step_for(&mut coord_a, 4).await;
    assert_eq!(wm_a.cursor_pos(), Some(place));
    assert!(!coord_a.is_forwarding_active(), "after PC-2 went home");

    // The virtual monitor goes away and Windows moves the cursor for a moment.
    wm_a.set_cursor_pos(Some((960, 540)));
    step_for(&mut coord_a, 2).await;
    coord_a.note_display_change();
    coord_a.keep_cursor_parked();
    assert_eq!(wm_a.cursor_pos(), Some(place));
    step_for(&mut coord_a, 2).await;
    assert!(!coord_a.is_forwarding_active(), "after a display change");

    // Someone takes the mouse of PC-1 and pushes it against that edge.
    wm_a.set_cursor_pos(Some((1500, 1000)));
    coord_a.keep_cursor_parked();
    step_for(&mut coord_a, 2).await;
    let (x, y) = place;
    assert!(coord_a.process_local_cursor_pos(x, y).is_some());
    assert!(coord_a.is_forwarding_active());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_cursor_that_windows_moved_goes_back_to_its_place() {
    let (mut coord_a, wm_a, mut coord_b, wm_b) = linked_pair().await;
    let place = Some((1919, 810));
    let centre = Some((960, 540));

    // PC-1 has given its mouse to PC-2 and its virtual monitor goes away.
    coord_a.switch_pc();
    wm_a.set_cursor_pos(centre);
    coord_a.keep_cursor_parked();
    assert_eq!(wm_a.cursor_pos(), place);

    // PC-2 waits while PC-1 uses its own mouse.
    step_for(&mut coord_b, 4).await;
    coord_a.switch_pc();
    step_for(&mut coord_b, 4).await;
    assert_eq!(wm_b.cursor_pos(), place);
    // The cursor moves first; that the monitors changed is only known a moment later.
    wm_b.set_cursor_pos(centre);
    coord_b.keep_cursor_parked();
    coord_b.note_display_change();
    coord_b.keep_cursor_parked();
    assert_eq!(wm_b.cursor_pos(), place);

    // Someone who uses the mouse of PC-2 keeps the cursor.
    assert_eq!(wm_b.cursor_cover(), place);
    wm_b.set_cursor_pos(Some((400, 300)));
    coord_b.keep_cursor_parked();
    assert_eq!(wm_b.cursor_cover(), None);
    wm_b.set_cursor_pos(centre);
    coord_b.keep_cursor_parked();
    assert_eq!(wm_b.cursor_pos(), centre);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_app_window_the_mouse_has_left_does_not_pull_the_cursor_back() {
    // PC-1 shows an app of PC-2 in a window that reaches the edge between them.
    let (mut coord_a, _wm_a, mut coord_b, wm_b) = linked_pair().await;
    coord_b.register_outbound_stream(
        9,
        StreamTarget::Display {
            monitor_id: "virtual".into(),
            rect_x: 1000,
            rect_y: 500,
            rect_w: 800,
            rect_h: 500,
        },
    );
    let mouse = |event| kvm_proto::ControlMessage::WindowStreamInput {
        stream_id: 9,
        event,
    };
    let at = |u_norm| {
        mouse(StreamInputEvent::MouseMoveAbs {
            u_norm,
            v_norm: 32_768,
        })
    };

    coord_a.send_control_message(at(65_535)).unwrap();
    step_for(&mut coord_b, 3).await;
    assert_eq!(wm_b.cursor_pos(), Some((1799, 750)), "used from PC-1");

    // The window still reports where the mouse was when it has already crossed.
    assert!(coord_a.process_local_cursor_pos(1919, 540).is_some());
    coord_a.send_control_message(at(65_535)).unwrap();
    coord_a
        .send_control_message(mouse(StreamInputEvent::MouseDelta { dx: 90, dy: 0 }))
        .unwrap();
    step_for(&mut coord_b, 6).await;
    assert!(coord_b.is_remote_controlling_us());
    assert_eq!(wm_b.cursor_pos(), Some((1, 540)));

    // Back on PC-1 the window works again.
    coord_a.panic_reclaim();
    step_for(&mut coord_b, 4).await;
    coord_a.send_control_message(at(0)).unwrap();
    step_for(&mut coord_b, 3).await;
    assert_eq!(wm_b.cursor_pos(), Some((1000, 750)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fast_move_through_the_corner_next_to_the_virtual_monitor_crosses() {
    let (mut coord_a, _wm_a, mut coord_b, _wm_b) = linked_pair().await;
    coord_a.set_virtual_rects(vec![(1920, 1080, 3840, 2160)]);

    // Down along the screen and past its bottom: PC-2 is not there.
    assert!(coord_a.process_local_cursor_pos(1700, 900).is_none());
    assert!(coord_a.process_local_cursor_pos(1710, 1000).is_none());
    assert!(coord_a.process_local_cursor_pos(1920, 1080).is_none());
    assert!(!coord_a.is_forwarding_active());

    // Right and a little down, from well inside the screen to the virtual monitor.
    assert!(coord_a.process_local_cursor_pos(1500, 1000).is_none());
    assert!(coord_a.process_local_cursor_pos(1700, 1030).is_none());
    let (edge, at) = coord_a.process_local_cursor_pos(1930, 1085).unwrap();
    assert_eq!((edge, at.x), (ScreenEdge::Right, 1));
    assert!((1030..1080).contains(&at.y), "{}", at.y);
    step_for(&mut coord_b, 4).await;
    assert!(coord_b.is_remote_controlling_us());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_mouse_goes_home_through_the_corner_next_to_the_virtual_monitor() {
    // PC-2 controls PC-1, whose right edge leads home. Its virtual monitor is at that corner.
    let (mut coord_a, wm_a, mut coord_b, _wm_b) = linked_pair().await;
    let virtual_monitor = (1920, 1080, 3840, 2160);
    coord_a.set_virtual_rects(vec![virtual_monitor]);
    assert!(coord_b.process_local_cursor_pos(0, 1000).is_some());
    step_for(&mut coord_a, 4).await;
    assert!(coord_a.is_remote_controlling_us());
    wm_a.set_cursor_pos(Some((1700, 1040)));
    step_for(&mut coord_a, 1).await;

    coord_b.coalescer().push_delta(240, 50);
    step_for(&mut coord_a, 4).await;
    assert!(!coord_a.is_remote_controlling_us());
    step_for(&mut coord_b, 4).await;
    assert!(!coord_b.is_forwarding_active());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_drag_with_the_peers_mouse_does_not_get_lost_on_the_virtual_monitor() {
    let (mut coord_a, wm_a, mut coord_b, _wm_b) = linked_pair().await;
    coord_a.set_virtual_rects(vec![(1920, 1080, 3840, 2160)]);
    assert!(coord_b.process_local_cursor_pos(0, 540).is_some());
    step_for(&mut coord_a, 4).await;
    assert!(coord_a.is_remote_controlling_us());
    coord_b
        .send_control_message(ControlMessage::MouseButton {
            button: 1,
            pressed: true,
        })
        .unwrap();
    for (dx, dy) in [(-100, 500), (300, 80)] {
        coord_b.coalescer().push_delta(dx, dy);
        step_for(&mut coord_a, 4).await;
    }
    let at = wm_a.cursor_pos().unwrap();
    assert!(!on_virtual_monitor(at), "nobody can see it at {at:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cursor_crosses_again_soon_after_it_came_back() {
    let (mut coord_a, _wm_a, mut coord_b, _wm_b) = linked_pair().await;
    assert!(coord_a.process_local_cursor_pos(1919, 540).is_some());
    step_for(&mut coord_b, 4).await;
    coord_a.coalescer().push_delta(-3, 0);
    step_for(&mut coord_b, 4).await;
    step_for(&mut coord_a, 4).await;
    assert!(!coord_a.is_forwarding_active(), "a twitch of the hand");

    // It is only a few pixels from the edge, and pushing on has to work.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(coord_a.process_local_cursor_pos(1919, 540).is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cursor_that_is_taken_back_to_where_it_waited_is_sent_home_again() {
    let (mut coord_a, _wm_a, mut coord_b, wm_b) = linked_pair().await;
    for by_hotkey in [false, true] {
        wm_b.set_cursor_pos(Some((0, 540)));
        assert!(coord_b.process_local_cursor_pos(0, 540).is_some());
        let (x, y) = wm_b.cursor_pos().unwrap();
        assert!(x > 1800, "it waits on the other side");
        step_for(&mut coord_a, 4).await;
        if by_hotkey {
            coord_b.switch_pc();
        } else {
            coord_b.coalescer().push_delta(3, 0);
            step_for(&mut coord_a, 4).await;
            step_for(&mut coord_b, 4).await;
        }
        assert!(!coord_b.is_forwarding_active());
        let home = wm_b.cursor_pos().unwrap();
        assert!(home.0 < 20, "{home:?}");

        // Windows had worked out a movement of the hand before the cursor was sent home.
        for _ in 0..2 {
            wm_b.set_cursor_pos(Some((x - 9, y - 6)));
            assert_eq!(coord_b.process_local_cursor_pos(x - 9, y - 6), None);
            assert_eq!(wm_b.cursor_pos(), Some(home));
            assert_eq!(coord_b.process_local_cursor_pos(home.0, home.1), None);
        }

        // The hand itself may go there.
        for at in [(900, 600), (x - 9, y - 6)] {
            wm_b.set_cursor_pos(Some(at));
            assert_eq!(coord_b.process_local_cursor_pos(at.0, at.1), None);
            assert_eq!(wm_b.cursor_pos(), Some(at));
        }
        step_for(&mut coord_a, 4).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cursor_brought_home_by_the_hotkey_waits_at_the_edge() {
    let (mut coord_a, wm_a, _coord_b, _wm_b) = linked_pair().await;
    wm_a.set_cursor_pos(Some((1919, 540)));
    step_for(&mut coord_a, 1).await;
    assert!(coord_a.is_forwarding_active());
    coord_a.switch_pc();
    assert_eq!(wm_a.cursor_pos(), Some((1919, 540)));

    step_for(&mut coord_a, 2).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    step_for(&mut coord_a, 2).await;
    assert!(!coord_a.is_forwarding_active());
}

/// Movement of the hand that reaches the other PC out of turn: the network does not keep it in
/// order with the messages that hand the mouse over.
fn send_movement_now(coord: &SessionCoordinator, dx: i32, dy: i32) {
    let pump = coord.pump();
    pump.set_paused(false);
    coord.coalescer().push_delta(dx, dy);
    pump.flush_now().unwrap();
    pump.set_paused(!coord.is_forwarding_active());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_that_arrives_after_the_mouse_went_home_leaves_the_waiting_cursor_alone() {
    // The mouse is on PC-2. PC-1 only waits, at the edge that leads there.
    let (mut coord_a, wm_a, mut coord_b, _wm_b) = linked_pair().await;
    coord_a.set_window_streaming_flags(true, true);
    assert!(coord_b.process_local_cursor_pos(0, 540).is_some());
    step_for(&mut coord_a, 4).await;
    assert!(coord_a.is_remote_controlling_us());
    coord_b.coalescer().push_delta(90, 0);
    step_for(&mut coord_a, 4).await;
    step_for(&mut coord_b, 4).await;
    step_for(&mut coord_a, 4).await;
    assert!(!coord_a.is_remote_controlling_us());
    let waits = wm_a.cursor_pos();

    send_movement_now(&coord_b, 60, -45);
    let late_click = ControlMessage::MouseButton {
        button: 1,
        pressed: true,
    };
    coord_b.send_control_message(late_click).unwrap();
    step_for(&mut coord_a, 4).await;
    assert!(!wm_a.any_mouse_button_held(), "it was meant for PC-2");
    tokio::time::sleep(Duration::from_millis(300)).await;
    step_for(&mut coord_a, 4).await;
    assert_eq!(
        (coord_a.is_forwarding_active(), wm_a.cursor_pos()),
        (false, waits),
        "nobody touches the mouse of PC-1"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_window_dragged_out_leaves_the_waiting_cursor_alone() {
    // The mouse of PC-2 drags a window of PC-1 over the edge.
    let (mut coord_a, wm_a, mut coord_b, _wm_b) = linked_pair().await;
    coord_a.set_window_streaming_flags(true, true);
    assert!(coord_b.process_local_cursor_pos(0, 540).is_some());
    step_for(&mut coord_a, 4).await;
    assert!(coord_a.is_remote_controlling_us());
    coord_b
        .send_control_message(ControlMessage::MouseButton {
            button: 1,
            pressed: true,
        })
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while wm_a.active_drag_window().is_none() {
        assert!(tokio::time::Instant::now() < deadline, "no click");
        step_for(&mut coord_a, 1).await;
    }
    coord_b.coalescer().push_delta(90, -300);
    let mut looks_after = 0;
    while looks_after < 50 {
        // As often as a session does.
        let _ = tokio::time::timeout(Duration::from_millis(4), coord_a.step()).await;
        let _ = coord_a.watch_cursor();
        if coord_a.is_remote_controlling_us() {
            assert!(tokio::time::Instant::now() < deadline, "the drag goes on");
        } else if !coord_a.mouse_pending() {
            looks_after += 1;
        }
    }

    assert_eq!(wm_a.active_drag_window(), None, "PC-2 has the window now");
    assert_eq!(
        (coord_a.is_forwarding_active(), wm_a.cursor_pos()),
        (false, Some((1919, 810))),
        "nobody touches the mouse of PC-1"
    );
    step_for(&mut coord_b, 4).await;
    assert!(!coord_b.is_forwarding_active());
    assert!(!coord_b.is_remote_controlling_us());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn movement_that_arrives_before_the_mouse_is_not_lost() {
    let (mut coord_a, _wm_a, mut coord_b, wm_b) = linked_pair().await;
    wm_b.set_cursor_pos(Some((1919, 810)));
    send_movement_now(&coord_a, 200, 10);
    send_movement_now(&coord_a, 100, 10);
    step_for(&mut coord_b, 2).await;
    assert_eq!(wm_b.cursor_pos(), Some((1919, 810)), "not here yet");

    assert!(coord_a.process_local_cursor_pos(1919, 540).is_some());
    step_for(&mut coord_b, 2).await;
    assert_eq!(wm_b.cursor_pos(), Some((301, 560)));
}

/// Handles everything that has arrived, like the loop of a session does. Counts how often the
/// cursor was put somewhere although the mouse did not come or go.
async fn settle(coord: &mut SessionCoordinator, wm: &MockWindowManager, placed: &AtomicU32) -> u32 {
    let mut unasked = 0;
    loop {
        let state =
            |c: &SessionCoordinator| (c.is_forwarding_active(), c.is_remote_controlling_us());
        let before = (state(coord), placed.load(Ordering::Relaxed));
        let mut hidden = wm.cursor_pos().is_some_and(on_virtual_monitor);
        let step = tokio::time::timeout(Duration::from_millis(3), coord.step()).await;
        let done = step.map(|result| result.unwrap()).is_err();
        // Movement that waited behind a wheel step may have arrived by now.
        hidden |= wm.cursor_pos().is_some_and(on_virtual_monitor);
        if done && !coord.is_forwarding_active() {
            let _ = coord.watch_cursor();
        }
        // Someone who uses an app on the virtual monitor from the other PC takes the cursor there.
        hidden |= wm.cursor_pos().is_some_and(on_virtual_monitor);
        if !hidden && before.0 == state(coord) {
            unasked += placed.load(Ordering::Relaxed) - before.1;
        }
        if done {
            return unasked;
        }
    }
}

/// One hand on the mouse of PC-2, with fast and slow movement, clicks and dragged windows over
/// both PCs. A window on PC-2 shows an app that runs on the virtual monitor of PC-1. Nobody
/// touches the mouse of PC-1. Returns how often the mouse changed PCs, how often it took a window
/// along, and what went wrong.
async fn play(seed: u64, turns: u32, bad_network: bool) -> (u32, u32, Vec<String>) {
    let sessions = connect_sessions(bad_network.then(|| BadNetwork::new(seed))).await;
    let hand = Arc::clone(&sessions.3);
    let ([mut coord_a, mut coord_b], [wm_a, wm_b], [placed_a, placed_b]) = link(sessions);
    let hidden = |at: Option<(i32, i32)>| at.is_some_and(on_virtual_monitor);
    coord_a.set_virtual_rects(vec![(1920, 1080, 3840, 2160)]);
    coord_a.register_outbound_stream(
        9,
        StreamTarget::Display {
            monitor_id: "virtual".into(),
            rect_x: 1920,
            rect_y: 1080,
            rect_w: 1920,
            rect_h: 1080,
        },
    );
    coord_a.set_window_streaming_flags(true, true);
    coord_b.set_window_streaming_flags(true, true);
    wm_a.set_cursor_pos(Some((1919, 810)));
    wm_b.set_cursor_pos(Some((900, 500)));
    let mut wrong = Vec::new();
    let mut button = None;
    let mut taken_along = 0;
    let mut random = Random(seed);
    let (mut dx, mut dy) = (0, 0);
    let mut crossings = 0;
    for turn in 0..turns {
        if turn % 6 == 0 {
            let reach = [8, 200, 900][random.below(3) as usize];
            dx = random.below(reach) as i32;
            dy = random.below(reach) as i32 - reach as i32 / 2;
            // Mostly to one side for a while, then to the other.
            if (turn / 18 % 2 == 0) == (random.below(4) > 0) {
                dx = -dx;
            }
        }
        let on_pc1 = coord_b.is_forwarding_active();
        let click = match button {
            None if random.below(12) == 0 => Some((1 + random.below(2) as u8, true)),
            Some(button) if random.below(3) == 0 => Some((button, false)),
            _ => None,
        };
        if let Some((which, pressed)) = click {
            button = pressed.then_some(which);
            if on_pc1 {
                hand.send_control(ControlMessage::MouseButton {
                    button: which,
                    pressed,
                })
                .unwrap();
            } else {
                press(&wm_b, which, pressed);
            }
        }
        if on_pc1 {
            let also = match random.below(8) {
                0 | 1 => Some(ControlMessage::KeyEvent {
                    scan_code: 0,
                    virtual_key: 0xE8,
                    pressed: random.below(2) == 0,
                }),
                2 => Some(ControlMessage::MouseWheel {
                    delta_x: 0,
                    delta_y: 120,
                }),
                _ => None,
            };
            if let Some(also) = also {
                hand.send_control(also).unwrap();
            }
            send_movement_now(&coord_b, dx, dy);
        } else {
            let (x, y) = wm_b.cursor_pos().unwrap();
            let (x, y) = ((x + dx).clamp(0, 1919), (y + dy).clamp(0, 1079));
            wm_b.set_cursor_pos(Some((x, y)));
            if x < 900 && (100..900).contains(&y) {
                coord_b.send_stream_input(
                    9,
                    StreamInputEvent::MouseMoveAbs {
                        u_norm: (x * 65_535 / 899) as u16,
                        v_norm: ((y - 100) * 65_535 / 799) as u16,
                    },
                );
                if random.below(6) == 0 {
                    for pressed in [true, false] {
                        let event = StreamInputEvent::MouseButton { button: 2, pressed };
                        coord_b.send_stream_input(9, event);
                    }
                }
            }
        }
        let before = (wm_a.cursor_pos(), wm_b.cursor_pos());
        let mut unasked = (0, 0);
        // A window goes along when it is held at the edge.
        let rests = random.below(if button == Some(1) { 3 } else { 12 }) == 0;
        let rounds = match (bad_network, rests) {
            (true, false) => 1,
            // Long enough for everything that is still on its way.
            (true, true) => 40,
            (false, _) => 3,
        };
        let (mut round, mut late) = (0, false);
        while round < rounds {
            unasked.1 += settle(&mut coord_b, &wm_b, &placed_b).await;
            unasked.0 += settle(&mut coord_a, &wm_a, &placed_a).await;
            let came_home = on_pc1 && !coord_a.is_remote_controlling_us();
            if !bad_network && round == 1 && came_home && !late && random.below(2) == 0 {
                send_movement_now(&coord_b, dx, dy);
                late = true;
            }
            // Clicks take their time.
            if bad_network || !(coord_a.mouse_pending() || coord_b.mouse_pending()) {
                round += 1;
            }
            if rests {
                tokio::time::sleep(Duration::from_millis(if bad_network { 5 } else { 90 })).await;
            }
        }
        let after = (wm_a.cursor_pos(), wm_b.cursor_pos());
        let still_there = on_pc1 && coord_b.is_forwarding_active();
        let still_home = !on_pc1 && !coord_b.is_forwarding_active();
        if !still_there && !still_home {
            crossings += 1;
            taken_along += u32::from(button == Some(1));
        }
        let mut report = |what: &str| {
            wrong.push(format!(
                "{turn}: {what}, {:?}, {before:?} to {after:?}",
                (dx, dy)
            ));
        };
        if unasked != (0, 0) {
            report(&format!("cursors were put elsewhere {unasked:?} times"));
        }
        if coord_a.is_forwarding_active() {
            report("PC-1 took over");
        }
        if coord_b.is_remote_controlling_us() {
            report("PC-2 thinks it is controlled");
        }
        if still_home && before.1 != after.1 {
            report("the cursor of PC-2 jumped");
        }
        if !bad_network || rests {
            if coord_b.is_forwarding_active() != coord_a.is_remote_controlling_us() {
                report("they disagree");
            }
            if coord_b.is_forwarding_active() && hidden(after.0) {
                report("the cursor is hidden");
            }
            let on_pc1 = coord_b.is_forwarding_active();
            let covers = [&wm_a, &wm_b].map(|wm| wm.cursor_cover().is_some());
            if covers[usize::from(!on_pc1)] {
                report("the cursor in use is covered");
            }
            if on_pc1 && !covers[1] {
                report("the waiting cursor of PC-2 shows");
            }
        }
        let moved = before
            .0
            .map(|(x, y)| ((x + dx).clamp(0, 1919), (y + dy).clamp(0, 1079)));
        // With a button held it comes back from the virtual monitor to where it was.
        let slipped = button.is_some() && hidden(before.0.map(|(x, y)| (x + dx, y + dy)));
        if !bad_network && still_there && after.0 != moved && !hidden(before.0) && !slipped {
            report("the cursor of PC-1 went elsewhere");
        }
        if wrong.len() > 8 {
            break;
        }
    }
    (crossings, taken_along, wrong)
}

/// More of it: `SEEDS=40 cargo test -p kvm-daemon only_the_hand -- --nocapture`
async fn play_often(bad_network: bool) {
    let seeds = std::env::var("SEEDS").ok().and_then(|n| n.parse().ok());
    let seeds = seeds.unwrap_or(1);
    let mut total = 0;
    for seed in 1..=seeds {
        let (crossings, with_window, wrong) = play(seed, 150, bad_network).await;
        println!("seed {seed}: {crossings} crossings, {with_window} with a window");
        assert!(wrong.is_empty(), "seed {seed}:\n{}", wrong.join("\n"));
        total += crossings;
    }
    // The hand of a single seed may hardly get to the edge.
    assert!(u64::from(total) > seeds, "{total} crossings");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_hand_moves_the_mouse_to_another_pc() {
    play_often(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_hand_moves_the_mouse_over_a_bad_network() {
    play_often(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_connection_puts_the_cursor_back_where_it_left() {
    let (mut coord_a, wm_a, coord_b, _wm_b) = linked_pair().await;
    wm_a.set_cursor_pos(Some((1919, 300)));
    step_for(&mut coord_a, 1).await;
    assert!(coord_a.is_forwarding_active());
    assert_eq!(wm_a.cursor_pos(), Some((1919, 810)), "it waits");

    drop(coord_b);
    coord_a.close_session();
    drop(coord_a);
    assert_eq!(wm_a.cursor_pos(), Some((1919, 300)));
}

/// Lets both PCs work for a while, like their session loops do.
async fn run_both([coord_a, coord_b]: [&mut SessionCoordinator; 2], time: Duration) {
    let end = tokio::time::Instant::now() + time;
    while tokio::time::Instant::now() < end {
        for coord in [&mut *coord_a, &mut *coord_b] {
            step_for(coord, 1).await;
            coord.leave_unusable_pc();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pc_that_gets_locked_gives_the_mouse_back() {
    let (mut coord_a, wm_a, mut coord_b, wm_b) = linked_pair().await;
    let short = Duration::from_millis(200);
    wm_a.set_cursor_pos(Some((1919, 300)));
    run_both([&mut coord_a, &mut coord_b], short).await;
    assert!(coord_a.is_forwarding_active() && coord_b.is_remote_controlling_us());

    wm_b.set_input_blocked(true);
    run_both([&mut coord_a, &mut coord_b], short).await;
    assert!(!coord_a.is_forwarding_active() && !coord_b.is_remote_controlling_us());
    let (x, _) = wm_a.cursor_pos().unwrap();
    assert!(
        (1900..1919).contains(&x),
        "next to the edge, not on it: {x}"
    );
    assert_eq!(coord_a.peer_problem(), Some(PeerProblem::Blocked));

    // Neither the edge nor the shortcut leads there while it is locked.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(coord_a.process_local_cursor_pos(960, 540).is_none());
    assert!(coord_a.process_local_cursor_pos(1919, 540).is_none());
    coord_a.switch_pc();
    assert!(!coord_a.is_forwarding_active());

    wm_b.set_input_blocked(false);
    wm_a.set_cursor_pos(Some((960, 540)));
    run_both([&mut coord_a, &mut coord_b], short).await;
    assert_eq!(coord_a.peer_problem(), None);
    assert!(coord_a.process_local_cursor_pos(1919, 540).is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pc_that_is_used_keeps_the_other_awake_when_asked_or_when_the_mouse_is_there() {
    let (mut coord_a, wm_a, mut coord_b, wm_b) = linked_pair().await;
    coord_a.keep_awake(false);
    step_for(&mut coord_b, 3).await;
    assert_eq!((wm_a.kept_awake(), wm_b.kept_awake()), (vec![], vec![]));

    coord_a.keep_awake(true);
    step_for(&mut coord_b, 3).await;
    assert_eq!((wm_a.kept_awake(), wm_b.kept_awake()), (vec![], vec![true]));

    coord_a.switch_pc();
    coord_a.keep_awake(false);
    step_for(&mut coord_b, 3).await;
    assert_eq!(wm_a.kept_awake(), [true], "Windows sees no input here");
    assert_eq!(wm_b.kept_awake(), [true, true]);
    coord_a.switch_pc();

    // A locked PC keeps running, but its screen may go off.
    wm_b.set_input_blocked(true);
    coord_b.leave_unusable_pc();
    coord_a.keep_awake(true);
    step_for(&mut coord_b, 5).await;
    assert_eq!(wm_b.kept_awake(), [true, true, false]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mouse_that_arrives_just_after_the_lock_goes_straight_back() {
    let (mut coord_a, _wm_a, mut coord_b, wm_b) = linked_pair().await;
    wm_b.set_input_blocked(true);
    coord_b.leave_unusable_pc();
    // PC-1 has not heard of it yet.
    assert!(coord_a.process_local_cursor_pos(1919, 540).is_some());
    let time = Duration::from_millis(200);
    run_both([&mut coord_a, &mut coord_b], time).await;
    assert!(!coord_a.is_forwarding_active() && !coord_b.is_remote_controlling_us());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn locking_the_pc_with_the_mouse_brings_it_home_and_lets_go_of_the_keys() {
    let (id_a, sess_a, id_b, sess_b) = make_paired_sessions().await;
    let wm_a = Arc::new(MockWindowManager::default());
    let (typed, rx) = flume::unbounded();
    let capture = Box::new(ChannelCapture { rx: Some(rx) });
    let emitted = Arc::new(Mutex::new(Vec::new()));
    let start = |sess, id, capture: Box<dyn InputCapture>, emu, wm| {
        SessionCoordinator::start_full(
            sess,
            id,
            capture,
            Box::new(SharedEmu(emu)),
            Box::new(SharedWindowMgr(wm)),
            Box::new(MockClipboardProvider::default()),
            None,
            NetworkQuality::Ethernet,
            false,
            true,
        )
        .unwrap()
    };
    let mut coord_a = start(sess_a, id_a, capture, Arc::default(), Arc::clone(&wm_a));
    let wm_b = Arc::new(MockWindowManager::default());
    let mut coord_b = start(
        sess_b,
        id_b,
        Box::new(MockInputCapture::new()),
        Arc::clone(&emitted),
        wm_b,
    );
    coord_a.switch_pc();

    // Windows keeps the L of Win+L to itself, and the release of both keys.
    typed
        .send(CapturedInputEvent::Key {
            scan_code: 0xE05B,
            virtual_key: 0x5B,
            pressed: true,
        })
        .unwrap();
    let wins = || {
        let is_win = |e: &EmulatedInputEvent| match e {
            EmulatedInputEvent::Key {
                virtual_key: 0x5B,
                pressed,
                ..
            } => Some(*pressed),
            _ => None,
        };
        emitted
            .lock()
            .unwrap()
            .iter()
            .filter_map(is_win)
            .collect::<Vec<_>>()
    };
    for _ in 0..6 {
        let _ = tokio::time::timeout(Duration::from_millis(15), coord_a.step()).await;
        let _ = tokio::time::timeout(Duration::from_millis(15), coord_b.step()).await;
    }
    assert_eq!(wins(), [true]);

    wm_a.set_input_blocked(true);
    coord_a.leave_unusable_pc();
    assert!(!coord_a.is_forwarding_active());
    for _ in 0..6 {
        let _ = tokio::time::timeout(Duration::from_millis(15), coord_b.step()).await;
    }
    assert!(!coord_b.is_remote_controlling_us());
    assert_eq!(wins().last(), Some(&false));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_mouse_comes_home_from_a_pc_that_no_longer_answers() {
    let net = BadNetwork::new(7);
    let sessions = connect_sessions(Some(Arc::clone(&net))).await;
    let ([mut coord_a, mut coord_b], [wm_a, _wm_b], _) = link(sessions);
    wm_a.set_cursor_pos(Some((1919, 300)));
    run_both([&mut coord_a, &mut coord_b], Duration::from_millis(1200)).await;
    assert!(
        coord_a.is_forwarding_active(),
        "delays are no reason to go home"
    );
    assert!(coord_b.is_remote_controlling_us());

    net.cut(true);
    run_both([&mut coord_a, &mut coord_b], Duration::from_millis(2600)).await;
    assert_eq!(coord_a.peer_problem(), Some(PeerProblem::Silent));
    assert!(!coord_a.is_forwarding_active());
    assert_eq!(wm_a.cursor_pos(), Some((1919, 300)));
    let _ = coord_a.process_local_cursor_pos(960, 540);
    assert!(coord_a.process_local_cursor_pos(1919, 540).is_none());

    net.cut(false);
    wm_a.set_cursor_pos(Some((960, 540)));
    run_both([&mut coord_a, &mut coord_b], Duration::from_millis(1200)).await;
    assert!(!coord_a.is_remote_controlling_us() && !coord_b.is_remote_controlling_us());
    wm_a.set_cursor_pos(Some((1919, 540)));
    run_both([&mut coord_a, &mut coord_b], Duration::from_millis(1200)).await;
    assert!(coord_a.is_forwarding_active() && coord_b.is_remote_controlling_us());
}
