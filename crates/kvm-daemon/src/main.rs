use kvm_core::{
    LockFreeDeltaCoalescer, NetworkQuality, UnifiedWindowAggregator, WindowId, WindowInfo,
};
use kvm_daemon::SessionCoordinator;
use kvm_discovery::{
    DeviceIdentity, InMemorySecretStore, MdnsPeerDiscovery, NetworkProfileStatus, PeerDiscovery,
    PinnedPeer, PinnedPeerStore, SecretStore, TofuVerificationCode, current_network_profile,
};
use kvm_input_capture::mock::MockInputCapture;
use kvm_input_capture::{CaptureConfig, CapturedInputEvent, InputCapture};
use kvm_input_emulation::mock::MockInputEmulation;
use kvm_input_emulation::{EmulatedInputEvent, InputEmulation};
use kvm_ipc::DEFAULT_IPC_ENDPOINT;
use kvm_proto::{HybridConfig, HybridListener, HybridSession, IconCache, PeerAuthPolicy};
use kvm_window_mgr::mock::MockWindowManager;
use kvm_window_mgr::{FocusResult, WindowManager};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};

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

/// Exercises Phase 0 + Phase 1A trait contracts cleanly without installing global OS hooks.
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

    let mut aggregator = UnifiedWindowAggregator::new();
    aggregator.replace_peer_windows(peer, windows);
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
        let count = verify_self_check().expect("Phase 1A self-check passes");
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
        "yestkvm-daemon Phase 1A starting"
    );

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
                        peer_id: kvm_core::PeerId::from_bytes(*remote_pub),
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
                        peer_id: kvm_core::PeerId::from_bytes(*remote_pub),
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

    let session = Arc::new(session);
    let mut coordinator = SessionCoordinator::start(
        session,
        create_platform_capture(),
        create_platform_emulation(),
        config.network_quality,
        args.forward,
    )
    .expect("start SessionCoordinator");

    match coordinator.run_until_disconnect().await {
        Ok(reason) => tracing::info!(%reason, "session ended cleanly"),
        Err(err) => tracing::error!(%err, "session terminated with error"),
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
