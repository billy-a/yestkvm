use kvm_core::{
    DpiDeltaScaler, DpiScale, EdgeDetector, LockFreeDeltaCoalescer, MonitorLink, MonitorRect,
    MonitorTopology, NetworkQuality, PeerId, UnifiedWindowAggregator, WindowId, WindowInfo,
};
use kvm_daemon::{
    ClipboardPayload, ClipboardSyncEngine, MockClipboardProvider, SessionCoordinator,
    UnifiedSwitcherEngine,
};
use kvm_discovery::{
    DeviceIdentity, InMemorySecretStore, MdnsPeerDiscovery, NetworkProfileStatus, PeerDiscovery,
    PinnedPeer, PinnedPeerStore, SecretStore, TofuVerificationCode, current_network_profile,
};
use kvm_input_capture::mock::MockInputCapture;
use kvm_input_capture::{CaptureConfig, CapturedInputEvent, InputCapture};
use kvm_input_emulation::mock::MockInputEmulation;
use kvm_input_emulation::{EmulatedInputEvent, InputEmulation};
use kvm_ipc::{
    DEFAULT_IPC_ENDPOINT, DaemonConfigSummary, IpcRequest, IpcResponse, IpcServer, OverlayIpcEvent,
    PeerMonitorItem, PeerSummary,
};
use kvm_proto::{
    FocusOutcome, HybridConfig, HybridListener, HybridSession, IconCache, PeerAuthPolicy,
    TransportSession,
};
use kvm_window_mgr::mock::MockWindowManager;
use kvm_window_mgr::{FocusResult, WindowManager};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, mpsc, oneshot};

const VERSION: &str = env!("CARGO_PKG_VERSION");

struct DaemonArgs {
    version: bool,
    check: bool,
    listen_port: u16,
    udp_port: u16,
    display_name: String,
    connect: Option<SocketAddr>,
    ephemeral: bool,
    pair: bool,
    forward: bool,
    clipboard_enabled: bool,
}

impl Default for DaemonArgs {
    fn default() -> Self {
        Self {
            version: false,
            check: false,
            listen_port: 24800,
            udp_port: 24801,
            display_name: default_host_name(),
            connect: None,
            ephemeral: false,
            pair: false,
            forward: false,
            clipboard_enabled: true,
        }
    }
}

fn default_host_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "yestkvm-node".into())
}

fn parse_args() -> Result<DaemonArgs, String> {
    let mut cfg = DaemonArgs::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--version" | "-V" => cfg.version = true,
            "--check" => cfg.check = true,
            "--ephemeral" => cfg.ephemeral = true,
            "--pair" => cfg.pair = true,
            "--forward" => cfg.forward = true,
            "--no-clipboard" => cfg.clipboard_enabled = false,
            "--listen" => {
                let raw = args.next().ok_or("--listen requires a port")?;
                cfg.listen_port = raw.parse().map_err(|_| format!("invalid port: {raw}"))?;
            }
            "--udp-port" => {
                let raw = args.next().ok_or("--udp-port requires a port")?;
                cfg.udp_port = raw.parse().map_err(|_| format!("invalid port: {raw}"))?;
            }
            "--name" => {
                cfg.display_name = args.next().ok_or("--name requires a value")?;
            }
            "--connect" => {
                let raw = args.next().ok_or("--connect requires <ip:port>")?;
                cfg.connect = Some(raw.parse().map_err(|_| format!("invalid addr: {raw}"))?);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(cfg)
}

/// Exercises Phase 0–1B trait contracts cleanly without installing global OS hooks.
fn verify_self_check() -> Result<usize, String> {
    let mut store = InMemorySecretStore::new();
    let identity = DeviceIdentity::load_or_create(&mut store).map_err(|e| e.to_string())?;
    let peer = identity.peer_id();
    let coalescer = Arc::new(LockFreeDeltaCoalescer::new());

    let mut capture = MockInputCapture::new();
    let rx = capture
        .start(CaptureConfig::default(), Arc::clone(&coalescer))
        .map_err(|e| e.to_string())?;
    capture
        .emit_test_event(CapturedInputEvent::MouseDelta { dx: 5, dy: -3 })
        .map_err(|e| e.to_string())?;
    capture
        .emit_test_event(CapturedInputEvent::OverlayTrigger)
        .map_err(|e| e.to_string())?;
    let _ = rx.try_recv();

    let delta = coalescer.drain();
    let mut emu = MockInputEmulation::new();
    emu.emit(EmulatedInputEvent::MouseMoveDelta {
        dx: delta.dx,
        dy: delta.dy,
    })
    .map_err(|e| e.to_string())?;

    let win_mgr = MockWindowManager::new(vec![WindowInfo {
        peer_id: peer,
        peer_name: "Local".into(),
        window_id: WindowId(1),
        app_name: "yestkvm".into(),
        title: "Self-Test".into(),
        icon_hash: Some(IconCache::compute_hash(b"icon")),
        is_elevated: false,
        last_active_ms: 1,
    }]);

    let windows = win_mgr.list_windows().map_err(|e| e.to_string())?;
    let focus = win_mgr
        .focus_window(WindowId(1))
        .map_err(|e| e.to_string())?;
    if focus != FocusResult::Focused {
        return Err(format!("unexpected focus result: {focus:?}"));
    }

    let mut switcher = UnifiedSwitcherEngine::new(peer, Box::new(MockWindowManager::new(windows)));
    let _ = switcher.refresh_local_windows()?;

    let mut aggregator = UnifiedWindowAggregator::new();
    aggregator.replace_peer_windows(
        peer,
        switcher
            .aggregator()
            .query("")
            .into_iter()
            .cloned()
            .collect(),
    );

    let clip_provider = MockClipboardProvider::new(Some(ClipboardPayload::Text("check".into())));
    let mut clip_engine = ClipboardSyncEngine::default();
    let _ = clip_engine.poll_local_changes(&clip_provider)?;
    let mut dpi_scaler = DpiDeltaScaler::new(DpiScale(100), DpiScale(200));
    let _ = dpi_scaler.scale_delta(2, 2);
    let mut topo = MonitorTopology::new();
    topo.set_peer_monitors(
        peer,
        vec![MonitorRect {
            id: "check-mon".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            dpi_scale: DpiScale::STANDARD,
        }],
    );
    let mut detector = EdgeDetector::default();
    let _ = detector.check_cursor(&topo, peer, 100, 100);

    capture.stop().map_err(|e| e.to_string())?;
    Ok(aggregator.len())
}

fn open_secret_store(ephemeral: bool) -> Box<dyn SecretStore> {
    if !ephemeral {
        #[cfg(target_os = "windows")]
        {
            return Box::new(kvm_discovery::windows_cred::WindowsCredentialStore::new());
        }
        #[cfg(target_os = "macos")]
        {
            return Box::new(kvm_discovery::macos_cred::MacosKeychainStore::new());
        }
    }
    Box::new(InMemorySecretStore::new())
}

fn create_platform_capture() -> Box<dyn InputCapture> {
    #[cfg(target_os = "windows")]
    {
        Box::new(kvm_input_capture::windows::WindowsInputCapture::new())
    }
    #[cfg(not(target_os = "windows"))]
    {
        Box::new(MockInputCapture::new())
    }
}

fn create_platform_emulation() -> Box<dyn InputEmulation> {
    #[cfg(target_os = "windows")]
    {
        Box::new(kvm_input_emulation::windows::WindowsInputEmulation::new())
    }
    #[cfg(not(target_os = "windows"))]
    {
        Box::new(MockInputEmulation::new())
    }
}

fn create_platform_window_mgr(local_peer_id: PeerId, name: &str) -> Box<dyn WindowManager> {
    #[cfg(target_os = "windows")]
    {
        Box::new(kvm_window_mgr::windows::WindowsWindowManager::new(
            local_peer_id,
            name,
        ))
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (local_peer_id, name);
        Box::new(MockWindowManager::default())
    }
}

fn create_platform_clipboard() -> Box<dyn kvm_daemon::ClipboardProvider> {
    #[cfg(target_os = "windows")]
    {
        Box::new(kvm_daemon::WindowsClipboardProvider)
    }
    #[cfg(not(target_os = "windows"))]
    {
        Box::new(MockClipboardProvider::default())
    }
}

fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };

    if args.version {
        println!("yestkvm-daemon {VERSION}");
        return;
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    if args.check {
        let count = verify_self_check().expect("Phase 1B self-check passes");
        tracing::info!(
            version = VERSION,
            ipc_endpoint = DEFAULT_IPC_ENDPOINT,
            tracked_windows = count,
            network_profile = ?current_network_profile(),
            "yestkvm-daemon self-check passed"
        );
        return;
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build Tokio runtime");

    rt.block_on(async_main(args));
}

enum DaemonCommand {
    FocusWindow {
        peer_id: PeerId,
        window_id: WindowId,
        reply: oneshot::Sender<FocusOutcome>,
    },
    SetClipboardEnabled {
        enabled: bool,
        reply: oneshot::Sender<DaemonConfigSummary>,
    },
    SetMonitorLink {
        link: MonitorLink,
        reply: oneshot::Sender<()>,
    },
    GetIcon {
        hash: [u8; 32],
        reply: oneshot::Sender<Option<(u32, u32, Vec<u8>)>>,
    },
}

struct IpcSnapshotState {
    connected_peer: Option<PeerId>,
    active_peer: Option<PeerId>,
    windows: Vec<WindowInfo>,
    monitors: Vec<PeerMonitorItem>,
    links: Vec<MonitorLink>,
    manual_peers: Vec<SocketAddr>,
    config: DaemonConfigSummary,
    cmd_tx: Option<mpsc::Sender<DaemonCommand>>,
}

impl IpcSnapshotState {
    fn new(config: DaemonConfigSummary) -> Self {
        Self {
            connected_peer: None,
            active_peer: None,
            windows: Vec::new(),
            monitors: Vec::new(),
            links: Vec::new(),
            manual_peers: Vec::new(),
            config,
            cmd_tx: None,
        }
    }
}

fn spawn_local_ipc_server(
    ipc_state: Arc<Mutex<IpcSnapshotState>>,
    store: Arc<Mutex<Box<dyn SecretStore>>>,
    overlay_bcast: broadcast::Sender<OverlayIpcEvent>,
) {
    tokio::spawn(async move {
        let mut server = match IpcServer::bind(DEFAULT_IPC_ENDPOINT) {
            Ok(srv) => srv,
            Err(err) => {
                tracing::error!(%err, endpoint = DEFAULT_IPC_ENDPOINT, "failed to bind local IPC server");
                return;
            }
        };
        tracing::info!(
            endpoint = DEFAULT_IPC_ENDPOINT,
            "local IPC server listening"
        );

        loop {
            match server.accept().await {
                Ok(mut conn) => {
                    let state_ref = Arc::clone(&ipc_state);
                    let store_ref = Arc::clone(&store);
                    let mut overlay_rx = overlay_bcast.subscribe();
                    tokio::spawn(async move {
                        loop {
                            match conn.recv::<IpcRequest>().await {
                                Ok(IpcRequest::Ping) => {
                                    let _ = conn
                                        .send(&IpcResponse::Pong {
                                            version: VERSION.into(),
                                        })
                                        .await;
                                }
                                Ok(IpcRequest::GetStatus) => {
                                    let resp = {
                                        let guard = state_ref.lock().expect("ipc snapshot mutex");
                                        IpcResponse::Status {
                                            active_peer: guard.active_peer,
                                            peer_count: usize::from(guard.active_peer.is_some()),
                                            window_count: guard.windows.len(),
                                        }
                                    };
                                    let _ = conn.send(&resp).await;
                                }
                                Ok(IpcRequest::GetConfig) => {
                                    let cfg = {
                                        state_ref.lock().expect("ipc snapshot mutex").config.clone()
                                    };
                                    let _ = conn.send(&IpcResponse::Config(cfg)).await;
                                }
                                Ok(IpcRequest::SetClipboardEnabled { enabled }) => {
                                    let (cmd_tx, cfg) = {
                                        let mut guard =
                                            state_ref.lock().expect("ipc snapshot mutex");
                                        guard.config.clipboard_enabled = enabled;
                                        (guard.cmd_tx.clone(), guard.config.clone())
                                    };
                                    if let Some(tx) = cmd_tx {
                                        let (reply_tx, reply_rx) = oneshot::channel();
                                        if tx
                                            .send(DaemonCommand::SetClipboardEnabled {
                                                enabled,
                                                reply: reply_tx,
                                            })
                                            .await
                                            .is_ok()
                                            && let Ok(updated) = reply_rx.await
                                        {
                                            let _ = conn.send(&IpcResponse::Config(updated)).await;
                                            continue;
                                        }
                                    }
                                    let _ = conn.send(&IpcResponse::Config(cfg)).await;
                                }
                                Ok(IpcRequest::ListWindows { filter }) => {
                                    let filtered: Vec<WindowInfo> = {
                                        let guard = state_ref.lock().expect("ipc snapshot mutex");
                                        let needle = filter.to_ascii_lowercase();
                                        guard
                                            .windows
                                            .iter()
                                            .filter(|w| {
                                                needle.is_empty()
                                                    || w.title
                                                        .to_ascii_lowercase()
                                                        .contains(&needle)
                                                    || w.app_name
                                                        .to_ascii_lowercase()
                                                        .contains(&needle)
                                            })
                                            .cloned()
                                            .collect()
                                    };
                                    let _ = conn.send(&IpcResponse::Windows(filtered)).await;
                                }
                                Ok(IpcRequest::FocusWindow { peer_id, window_id }) => {
                                    let cmd_tx = {
                                        state_ref.lock().expect("ipc snapshot mutex").cmd_tx.clone()
                                    };
                                    let resp = if let Some(tx) = cmd_tx {
                                        let (reply_tx, reply_rx) = oneshot::channel();
                                        if tx
                                            .send(DaemonCommand::FocusWindow {
                                                peer_id,
                                                window_id,
                                                reply: reply_tx,
                                            })
                                            .await
                                            .is_ok()
                                        {
                                            match reply_rx.await {
                                                Ok(outcome) => IpcResponse::FocusOutcome(outcome),
                                                Err(_) => IpcResponse::Error(
                                                    "focus command cancelled".into(),
                                                ),
                                            }
                                        } else {
                                            IpcResponse::FocusOutcome(FocusOutcome::NotFound)
                                        }
                                    } else {
                                        IpcResponse::FocusOutcome(FocusOutcome::NotFound)
                                    };
                                    let _ = conn.send(&resp).await;
                                }
                                Ok(IpcRequest::ListPeers) => {
                                    let active = {
                                        state_ref.lock().expect("ipc snapshot mutex").connected_peer
                                    };
                                    let pinned = {
                                        let guard = store_ref.lock().expect("secret store mutex");
                                        PinnedPeerStore::load_all(guard.as_ref())
                                            .unwrap_or_default()
                                    };
                                    let mut peers: Vec<PeerSummary> = pinned
                                        .into_iter()
                                        .map(|p| PeerSummary {
                                            connected: active == Some(p.peer_id),
                                            peer_id: p.peer_id,
                                            display_name: p.display_name,
                                        })
                                        .collect();
                                    if let Some(active_id) = active
                                        && !peers.iter().any(|p| p.peer_id == active_id)
                                    {
                                        peers.push(PeerSummary {
                                            peer_id: active_id,
                                            display_name: format!("peer-{}", active_id.short_hex()),
                                            connected: true,
                                        });
                                    }
                                    let _ = conn.send(&IpcResponse::Peers(peers)).await;
                                }
                                Ok(IpcRequest::ListMonitors) => {
                                    let (monitors, links) = {
                                        let guard = state_ref.lock().expect("ipc snapshot mutex");
                                        (guard.monitors.clone(), guard.links.clone())
                                    };
                                    let _ =
                                        conn.send(&IpcResponse::Monitors { monitors, links }).await;
                                }
                                Ok(IpcRequest::SetMonitorLink {
                                    source_peer,
                                    source_monitor_id,
                                    source_edge,
                                    target_peer,
                                    target_monitor_id,
                                }) => {
                                    let link = MonitorLink {
                                        source_peer,
                                        source_monitor_id,
                                        source_edge,
                                        target_peer,
                                        target_monitor_id,
                                    };
                                    let cmd_tx = {
                                        let mut guard =
                                            state_ref.lock().expect("ipc snapshot mutex");
                                        guard.links.retain(|existing| {
                                            !(existing.source_peer == link.source_peer
                                                && existing.source_monitor_id
                                                    == link.source_monitor_id
                                                && existing.source_edge == link.source_edge)
                                        });
                                        guard.links.push(link.clone());
                                        guard.cmd_tx.clone()
                                    };
                                    if let Some(tx) = cmd_tx {
                                        let (reply_tx, reply_rx) = oneshot::channel();
                                        let _ = tx
                                            .send(DaemonCommand::SetMonitorLink {
                                                link,
                                                reply: reply_tx,
                                            })
                                            .await;
                                        let _ = reply_rx.await;
                                    }
                                    let _ = conn
                                        .send(&IpcResponse::Ok {
                                            message: "monitor link updated".into(),
                                        })
                                        .await;
                                }
                                Ok(IpcRequest::AddManualPeer { endpoint }) => {
                                    let resp = match endpoint.parse::<SocketAddr>() {
                                        Ok(addr) => {
                                            let mut guard =
                                                state_ref.lock().expect("ipc snapshot mutex");
                                            if !guard.manual_peers.contains(&addr) {
                                                guard.manual_peers.push(addr);
                                            }
                                            IpcResponse::Ok {
                                                message: format!(
                                                    "added manual peer fallback {addr}"
                                                ),
                                            }
                                        }
                                        Err(e) => IpcResponse::Error(format!(
                                            "invalid peer <ip:port> '{endpoint}': {e}"
                                        )),
                                    };
                                    let _ = conn.send(&resp).await;
                                }
                                Ok(IpcRequest::UnpairPeer { peer_id }) => {
                                    let removed = {
                                        let mut guard =
                                            store_ref.lock().expect("secret store mutex");
                                        PinnedPeerStore::remove_peer(guard.as_mut(), &peer_id)
                                    };
                                    let resp = match removed {
                                        Ok(true) => IpcResponse::Ok {
                                            message: format!(
                                                "unpaired peer {}",
                                                peer_id.short_hex()
                                            ),
                                        },
                                        Ok(false) => IpcResponse::Error(format!(
                                            "peer {} not found in keystore",
                                            peer_id.short_hex()
                                        )),
                                        Err(e) => IpcResponse::Error(format!("unpair failed: {e}")),
                                    };
                                    let _ = conn.send(&resp).await;
                                }
                                Ok(IpcRequest::GetIcon { hash }) => {
                                    let cmd_tx = {
                                        state_ref.lock().expect("ipc snapshot mutex").cmd_tx.clone()
                                    };
                                    let mut icon_resp =
                                        IpcResponse::Error("icon unavailable".into());
                                    if let Some(tx) = cmd_tx {
                                        let (reply_tx, reply_rx) = oneshot::channel();
                                        if tx
                                            .send(DaemonCommand::GetIcon {
                                                hash,
                                                reply: reply_tx,
                                            })
                                            .await
                                            .is_ok()
                                            && let Ok(Some((width, height, rgba))) = reply_rx.await
                                        {
                                            icon_resp = IpcResponse::Icon {
                                                hash,
                                                width,
                                                height,
                                                rgba,
                                            };
                                        }
                                    }
                                    let _ = conn.send(&icon_resp).await;
                                }
                                Ok(IpcRequest::SubscribeOverlay) => {
                                    while let Ok(ev) = overlay_rx.recv().await {
                                        if conn.send(&IpcResponse::OverlayEvent(ev)).await.is_err()
                                        {
                                            break;
                                        }
                                    }
                                    break;
                                }
                                Err(_) => break,
                            }
                        }
                    });
                }
                Err(err) => {
                    tracing::warn!(%err, "IPC accept error");
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }
        }
    });
}

async fn async_main(args: DaemonArgs) {
    let profile = current_network_profile();
    if profile == NetworkProfileStatus::Public {
        #[cfg(target_os = "windows")]
        tracing::warn!("{}", kvm_discovery::windows_cred::public_profile_guidance());
        #[cfg(not(target_os = "windows"))]
        tracing::warn!("network profile is Public; mDNS/LAN connections may be blocked");
    }

    #[cfg(target_os = "windows")]
    if !kvm_input_capture::windows::has_physical_mouse() {
        tracing::warn!(
            "no physical mouse detected (SM_MOUSEPRESENT == 0): Windows hides the hardware cursor unless Mouse Keys or a physical mouse is attached"
        );
    }

    let store = Arc::new(Mutex::new(open_secret_store(args.ephemeral)));
    let identity = {
        let mut guard = store.lock().expect("secret store mutex");
        DeviceIdentity::load_or_create(guard.as_mut()).expect("load or create device identity")
    };
    let local_peer_id = identity.peer_id();
    tracing::info!(
        peer_id = %local_peer_id.short_hex(),
        name = %args.display_name,
        listen_port = args.listen_port,
        udp_port = args.udp_port,
        clipboard = args.clipboard_enabled,
        profile = ?profile,
        "yestkvm-daemon starting"
    );

    let daemon_cfg = DaemonConfigSummary {
        display_name: args.display_name.clone(),
        listen_port: args.listen_port,
        udp_port: args.udp_port,
        clipboard_enabled: args.clipboard_enabled,
        network_profile: format!("{profile:?}"),
    };
    let mut initial_state = IpcSnapshotState::new(daemon_cfg.clone());
    if let Ok(local_mons) =
        create_platform_window_mgr(local_peer_id, &args.display_name).list_monitors()
    {
        initial_state.monitors = local_mons
            .into_iter()
            .map(|monitor| PeerMonitorItem {
                peer_id: local_peer_id,
                monitor,
            })
            .collect();
    }

    let ipc_state = Arc::new(Mutex::new(initial_state));
    let (overlay_bcast_tx, _) = broadcast::channel::<OverlayIpcEvent>(64);
    spawn_local_ipc_server(
        Arc::clone(&ipc_state),
        Arc::clone(&store),
        overlay_bcast_tx.clone(),
    );

    let (overlay_tx, overlay_rx) = flume::unbounded::<OverlayIpcEvent>();
    std::thread::spawn(move || {
        while let Ok(ev) = overlay_rx.recv() {
            let _ = overlay_bcast_tx.send(ev);
        }
    });

    let mut discovery = MdnsPeerDiscovery::new(local_peer_id);
    if let Ok(disc_rx) = discovery.start(&args.display_name, args.listen_port, args.udp_port) {
        std::thread::spawn(move || {
            while let Ok(ev) = disc_rx.recv() {
                tracing::info!(event = ?ev, "mDNS discovery update");
            }
        });
    }

    let config = HybridConfig {
        network_quality: NetworkQuality::WifiGood,
        ..HybridConfig::default()
    };

    let session = if let Some(target_addr) = args.connect {
        let udp_bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
        let store_clone = Arc::clone(&store);
        let policy = PeerAuthPolicy::TofuPairing(Arc::new(move |local_pub, remote_pub| {
            let code = TofuVerificationCode::derive(local_pub, remote_pub);
            tracing::info!(tofu_code = %code, "TOFU verification code for peer");
            if args.pair {
                let mut guard = store_clone.lock().expect("secret store mutex");
                let _ = PinnedPeerStore::pin_peer(
                    guard.as_mut(),
                    PinnedPeer {
                        peer_id: PeerId::from_bytes(*remote_pub),
                        display_name: "remote-peer".into(),
                    },
                );
                true
            } else {
                false
            }
        }));
        HybridSession::connect_pairing(
            target_addr,
            udp_bind,
            &identity.keypair,
            &args.display_name,
            policy,
            config,
        )
        .await
        .expect("connect to peer")
    } else {
        let tcp_bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), args.listen_port);
        let udp_bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), args.udp_port);
        let listener = HybridListener::bind(
            tcp_bind,
            udp_bind,
            identity.keypair.clone(),
            &args.display_name,
            config,
        )
        .await
        .expect("bind HybridListener");
        let store_clone = Arc::clone(&store);
        let policy = if args.pair {
            PeerAuthPolicy::TofuPairing(Arc::new(move |local_pub, remote_pub| {
                let code = TofuVerificationCode::derive(local_pub, remote_pub);
                tracing::info!(tofu_code = %code, "TOFU verification code accepted");
                let mut guard = store_clone.lock().expect("secret store mutex");
                let _ = PinnedPeerStore::pin_peer(
                    guard.as_mut(),
                    PinnedPeer {
                        peer_id: PeerId::from_bytes(*remote_pub),
                        display_name: "paired-peer".into(),
                    },
                );
                true
            }))
        } else {
            PeerAuthPolicy::PinnedOnly(Arc::new(move |peer_id| {
                let guard = store_clone.lock().expect("secret store mutex");
                PinnedPeerStore::is_pinned(guard.as_ref(), peer_id).unwrap_or(false)
            }))
        };
        tracing::info!("waiting for incoming peer connection...");
        listener.accept(policy).await.expect("accept peer")
    };

    let remote_peer_id = session.peer_id();
    let session = Arc::new(session);
    let mut coordinator = SessionCoordinator::start_full(
        session,
        local_peer_id,
        create_platform_capture(),
        create_platform_emulation(),
        create_platform_window_mgr(local_peer_id, &args.display_name),
        create_platform_clipboard(),
        Some(overlay_tx),
        config.network_quality,
        args.forward,
        args.clipboard_enabled,
    )
    .expect("start SessionCoordinator");

    if let Err(err) = coordinator.sync_local_windows() {
        tracing::warn!(%err, "initial local window sync failed");
    }
    if let Err(err) = coordinator.sync_local_monitors() {
        tracing::warn!(%err, "initial local monitor sync failed");
    }

    let (cmd_tx, mut cmd_rx) = mpsc::channel::<DaemonCommand>(64);
    {
        let mut guard = ipc_state.lock().expect("ipc snapshot mutex");
        for link in guard.links.clone() {
            coordinator.add_monitor_link(link);
        }
        guard.cmd_tx = Some(cmd_tx);
    }

    #[cfg(target_os = "windows")]
    let watcher_res = kvm_window_mgr::windows::WindowsWindowWatcher::start();
    #[cfg(not(target_os = "windows"))]
    let watcher_res: Result<((), flume::Receiver<kvm_window_mgr::WindowChangeEvent>), ()> = Err(());

    let watcher_rx = match watcher_res {
        Ok((_watcher, rx)) => {
            // Keep watcher alive until runtime exits.
            std::mem::forget(_watcher);
            Some(rx)
        }
        Err(_) => None,
    };

    let mut clipboard_tick = tokio::time::interval(std::time::Duration::from_millis(250));
    clipboard_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut edge_tick = tokio::time::interval(std::time::Duration::from_millis(16));
    edge_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            step_res = coordinator.step() => {
                match step_res {
                    Ok(Some(reason)) => {
                        tracing::info!(%reason, "session ended cleanly");
                        break;
                    }
                    Ok(None) => {}
                    Err(err) => {
                        tracing::error!(%err, "session terminated with error");
                        break;
                    }
                }
            }
            Some(cmd) = cmd_rx.recv() => {
                handle_daemon_command(cmd, &mut coordinator, &ipc_state);
            }
            _ = clipboard_tick.tick() => {
                if let Err(err) = coordinator.sync_clipboard_now() {
                    tracing::debug!(%err, "clipboard poll skipped");
                }
            }
            _ = edge_tick.tick(), if !coordinator.topology().links().is_empty() => {
                #[cfg(target_os = "windows")]
                if let Some((cx, cy)) = kvm_window_mgr::windows::cursor_pos() {
                    let _ = coordinator.process_local_cursor_pos(cx, cy);
                }
            }
            win_ev = async {
                match &watcher_rx {
                    Some(rx) => rx.recv_async().await,
                    None => std::future::pending().await,
                }
            } => {
                if win_ev.is_ok() {
                    if let Some(rx) = &watcher_rx {
                        while rx.try_recv().is_ok() {}
                    }
                    let _ = coordinator.sync_local_windows();
                }
            }
        }

        if let Ok(mut guard) = ipc_state.lock() {
            guard.connected_peer = Some(remote_peer_id);
            guard.active_peer = coordinator.is_forwarding_active().then_some(remote_peer_id);
            guard.config.clipboard_enabled = coordinator.is_clipboard_enabled();
            guard.windows = coordinator
                .switcher()
                .aggregator()
                .query("")
                .into_iter()
                .cloned()
                .collect();
            guard.monitors = coordinator
                .topology()
                .all_monitors()
                .iter()
                .map(|(peer_id, monitor)| PeerMonitorItem {
                    peer_id: *peer_id,
                    monitor: monitor.clone(),
                })
                .collect();
            guard.links = coordinator.topology().links().to_vec();
        }
    }

    if let Ok(mut guard) = ipc_state.lock() {
        guard.cmd_tx = None;
        guard.connected_peer = None;
        guard.active_peer = None;
    }
    let _ = discovery.stop();
}

fn handle_daemon_command(
    cmd: DaemonCommand,
    coordinator: &mut SessionCoordinator,
    ipc_state: &Arc<Mutex<IpcSnapshotState>>,
) {
    match cmd {
        DaemonCommand::FocusWindow {
            peer_id,
            window_id,
            reply,
        } => {
            let outcome = coordinator.focus_window_via_ipc(peer_id, window_id);
            let _ = reply.send(outcome);
        }
        DaemonCommand::SetClipboardEnabled { enabled, reply } => {
            coordinator.set_clipboard_enabled(enabled);
            let cfg = {
                let mut guard = ipc_state.lock().expect("ipc snapshot mutex");
                guard.config.clipboard_enabled = enabled;
                guard.config.clone()
            };
            let _ = reply.send(cfg);
        }
        DaemonCommand::SetMonitorLink { link, reply } => {
            coordinator.add_monitor_link(link);
            let _ = reply.send(());
        }
        DaemonCommand::GetIcon { hash, reply } => {
            let _ = reply.send(coordinator.switcher().get_cached_icon(&hash));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase0_pipeline_smoke_test_passes() {
        assert_eq!(verify_self_check().unwrap(), 1);
    }
}
