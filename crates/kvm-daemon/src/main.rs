use kvm_core::{
    LockFreeDeltaCoalescer, NetworkQuality, PeerId, UnifiedWindowAggregator, WindowId, WindowInfo,
};
use kvm_daemon::{SessionCoordinator, UnifiedSwitcherEngine};
use kvm_discovery::{
    DeviceIdentity, InMemorySecretStore, MdnsPeerDiscovery, NetworkProfileStatus, PeerDiscovery,
    PinnedPeer, PinnedPeerStore, SecretStore, TofuVerificationCode, current_network_profile,
};
use kvm_input_capture::mock::MockInputCapture;
use kvm_input_capture::{CaptureConfig, CapturedInputEvent, InputCapture};
use kvm_input_emulation::mock::MockInputEmulation;
use kvm_input_emulation::{EmulatedInputEvent, InputEmulation};
use kvm_ipc::{DEFAULT_IPC_ENDPOINT, IpcRequest, IpcResponse, IpcServer, OverlayIpcEvent};
use kvm_proto::{
    HybridConfig, HybridListener, HybridSession, IconCache, PeerAuthPolicy, TransportSession,
};
use kvm_window_mgr::mock::MockWindowManager;
use kvm_window_mgr::{FocusResult, WindowManager};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;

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
    capture.stop().map_err(|e| e.to_string())?;
    Ok(aggregator.len())
}

fn open_secret_store(ephemeral: bool) -> Box<dyn SecretStore> {
    if !ephemeral {
        #[cfg(target_os = "windows")]
        {
            return Box::new(kvm_discovery::windows_cred::WindowsCredentialStore::new());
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

#[derive(Default)]
struct IpcSnapshotState {
    active_peer: Option<PeerId>,
    windows: Vec<WindowInfo>,
}

fn spawn_local_ipc_server(
    ipc_state: Arc<Mutex<IpcSnapshotState>>,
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
                                Ok(IpcRequest::ListPeers) => {
                                    let _ = conn.send(&IpcResponse::Peers(Vec::new())).await;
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
                                Ok(other) => {
                                    let _ = conn
                                        .send(&IpcResponse::Error(format!(
                                            "IPC command not active in single-session mode: {other:?}"
                                        )))
                                        .await;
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
        profile = ?profile,
        "yestkvm-daemon Phase 1B starting"
    );

    let ipc_state = Arc::new(Mutex::new(IpcSnapshotState::default()));
    let (overlay_bcast_tx, _) = broadcast::channel::<OverlayIpcEvent>(64);
    spawn_local_ipc_server(Arc::clone(&ipc_state), overlay_bcast_tx.clone());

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
    let mut coordinator = SessionCoordinator::start_with_windows(
        session,
        create_platform_capture(),
        create_platform_emulation(),
        create_platform_window_mgr(local_peer_id, &args.display_name),
        Some(overlay_tx),
        config.network_quality,
        args.forward,
    )
    .expect("start SessionCoordinator");

    if let Err(err) = coordinator.sync_local_windows() {
        tracing::warn!(%err, "initial local window sync failed");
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

    loop {
        if let Some(rx) = &watcher_rx {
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
                Ok(_) = rx.recv_async() => {
                    while rx.try_recv().is_ok() {}
                    let _ = coordinator.sync_local_windows();
                }
            }
        } else {
            match coordinator.step().await {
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

        if let Ok(mut guard) = ipc_state.lock() {
            guard.active_peer = coordinator.is_forwarding_active().then_some(remote_peer_id);
            guard.windows = coordinator
                .switcher()
                .aggregator()
                .query("")
                .into_iter()
                .cloned()
                .collect();
        }
    }

    let _ = discovery.stop();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase0_pipeline_smoke_test_passes() {
        assert_eq!(verify_self_check().unwrap(), 1);
    }
}
