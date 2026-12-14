use crate::{
    ClipboardPayload, ClipboardSyncEngine, MockClipboardProvider, SessionCoordinator,
    UnifiedSwitcherEngine, encode_icon_blob, encode_thumbnail_blob,
};
use kvm_core::{
    DpiDeltaScaler, DpiScale, EdgeDetector, LockFreeDeltaCoalescer, MonitorLink, MonitorRect,
    MonitorTopology, NetworkQuality, PeerId, ScreenEdge, UnifiedWindowAggregator, WindowId,
    WindowInfo,
};
use kvm_discovery::{
    DeviceIdentity, DiscoveryEvent, InMemorySecretStore, MdnsPeerDiscovery, NetworkProfileStatus,
    PeerDiscovery, PinnedPeer, PinnedPeerStore, SecretStore, TofuVerificationCode,
    current_network_profile,
};
use kvm_input_capture::mock::MockInputCapture;
use kvm_input_capture::{CaptureConfig, CapturedInputEvent, InputCapture};
use kvm_input_emulation::mock::MockInputEmulation;
use kvm_input_emulation::{EmulatedInputEvent, InputEmulation};
use kvm_ipc::{
    DEFAULT_IPC_ENDPOINT, DaemonConfigSummary, DiagnosticsSnapshot, DiscoveredPeerItem, IpcRequest,
    IpcResponse, IpcServer, OverlayIpcEvent, PeerMonitorItem, PeerSummary, PendingPairingInfo,
    SetupStateSnapshot,
};
use kvm_proto::{
    FocusOutcome, HybridConfig, HybridListener, HybridSession, IconCache, PeerAuthPolicy,
    TransportSession,
};
use kvm_window_mgr::mock::MockWindowManager;
use kvm_window_mgr::{FocusResult, WindowManager};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::sync::{Notify, broadcast, mpsc, oneshot};

const VERSION: &str = env!("CARGO_PKG_VERSION");

const fn default_true() -> bool {
    true
}

const fn default_sensitivity_pct() -> u16 {
    100
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PersistedPrefs {
    #[serde(default = "default_true")]
    unified_alt_tab: bool,
    #[serde(default = "default_true")]
    clipboard_enabled: bool,
    #[serde(default)]
    preferred_edge: Option<ScreenEdge>,
    #[serde(default)]
    dpi_scaling_enabled: bool,
    #[serde(default = "default_sensitivity_pct")]
    mouse_sensitivity_pct: u16,
}

impl Default for PersistedPrefs {
    fn default() -> Self {
        Self {
            unified_alt_tab: true,
            clipboard_enabled: true,
            preferred_edge: None,
            dpi_scaling_enabled: false,
            mouse_sensitivity_pct: 100,
        }
    }
}

fn prefs_file_path() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(|dir| PathBuf::from(dir).join("yestkvm").join("config.json"))
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .map(|dir| dir.join("yestkvm").join("config.json"))
    }
}

fn load_persisted_prefs(ephemeral: bool) -> PersistedPrefs {
    if ephemeral {
        return PersistedPrefs::default();
    }
    let Some(path) = prefs_file_path() else {
        return PersistedPrefs::default();
    };
    let Ok(raw) = std::fs::read_to_string(path) else {
        return PersistedPrefs::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_persisted_prefs(ephemeral: bool, prefs: &PersistedPrefs) {
    if ephemeral {
        return;
    }
    let Some(path) = prefs_file_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(prefs) {
        let _ = std::fs::write(path, json);
    }
}

#[cfg(target_os = "windows")]
struct HighResTimerGuard(u32);

#[cfg(target_os = "windows")]
impl HighResTimerGuard {
    fn new(period_ms: u32) -> Self {
        // SAFETY: Requests 1 ms multimedia timer period during active KVM forwarding.
        unsafe {
            let _ = windows::Win32::Media::timeBeginPeriod(period_ms);
        }
        Self(period_ms)
    }
}

#[cfg(target_os = "windows")]
impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        // SAFETY: Restores default OS timer resolution cleanly on session teardown.
        unsafe {
            let _ = windows::Win32::Media::timeEndPeriod(self.0);
        }
    }
}

#[cfg(target_os = "windows")]
fn enable_daemon_dpi_awareness() {
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    // SAFETY: Configures Per-Monitor V2 DPI awareness before monitor/cursor queries so scaled
    // displays (e.g. 150%/200%) report real physical pixel dimensions rather than virtualized 100%.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

#[cfg(target_os = "windows")]
struct HighPriorityGuard(bool);

#[cfg(target_os = "windows")]
impl HighPriorityGuard {
    fn new() -> Self {
        use windows::Win32::System::Threading::{
            GetCurrentProcess, HIGH_PRIORITY_CLASS, SetPriorityClass,
        };
        // SAFETY: Elevating process scheduling priority during active sessions reduces input jitter.
        let ok = unsafe { SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS) }.is_ok();
        Self(ok)
    }
}

#[cfg(target_os = "windows")]
impl Drop for HighPriorityGuard {
    fn drop(&mut self) {
        if self.0 {
            use windows::Win32::System::Threading::{
                GetCurrentProcess, NORMAL_PRIORITY_CLASS, SetPriorityClass,
            };
            // SAFETY: Restores default scheduling priority when the KVM session disconnects.
            unsafe {
                let _ = SetPriorityClass(GetCurrentProcess(), NORMAL_PRIORITY_CLASS);
            }
        }
    }
}

#[cfg(target_os = "windows")]
struct WifiLowLatencyGuard {
    handle: windows::Win32::Foundation::HANDLE,
    guids: Vec<windows::core::GUID>,
}

#[cfg(target_os = "windows")]
impl WifiLowLatencyGuard {
    fn new() -> Self {
        use std::ffi::c_void;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::NetworkManagement::WiFi::{
            WLAN_INTERFACE_INFO_LIST, WlanCloseHandle, WlanEnumInterfaces, WlanFreeMemory,
            WlanOpenHandle, WlanSetInterface, wlan_intf_opcode_media_streaming_mode,
        };

        let mut handle = HANDLE::default();
        let mut negotiated: u32 = 0;
        // SAFETY: Opens a temporary WLAN client handle to enable Windows Media Streaming Mode.
        let open_res = unsafe { WlanOpenHandle(2, None, &raw mut negotiated, &raw mut handle) };
        if open_res != 0 || handle.is_invalid() {
            return Self {
                handle: HANDLE::default(),
                guids: Vec::new(),
            };
        }

        let mut list_ptr: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
        // SAFETY: `handle` is open; `list_ptr` is freed via `WlanFreeMemory` below.
        let enum_res = unsafe { WlanEnumInterfaces(handle, None, &raw mut list_ptr) };
        let mut guids = Vec::new();
        if enum_res == 0 && !list_ptr.is_null() {
            // SAFETY: `list_ptr` points to a valid `WLAN_INTERFACE_INFO_LIST` with `dwNumberOfItems` entries.
            let infos = unsafe {
                let count = (*list_ptr).dwNumberOfItems as usize;
                std::slice::from_raw_parts((*list_ptr).InterfaceInfo.as_ptr(), count)
            };
            let enable: u32 = 1;
            for info in infos {
                let guid = info.InterfaceGuid;
                // SAFETY: `handle` is open and `enable` is a 4-byte boolean (`BOOL`) as required by opcode.
                let set_res = unsafe {
                    WlanSetInterface(
                        handle,
                        &raw const guid,
                        wlan_intf_opcode_media_streaming_mode,
                        std::mem::size_of::<u32>() as u32,
                        (&raw const enable).cast::<c_void>(),
                        None,
                    )
                };
                if set_res == 0 {
                    guids.push(guid);
                }
            }
            // SAFETY: `list_ptr` was allocated by `WlanEnumInterfaces`.
            unsafe {
                WlanFreeMemory(list_ptr.cast());
            }
        }

        if guids.is_empty() {
            // SAFETY: Nothing enabled; close the WLAN handle immediately.
            unsafe {
                let _ = WlanCloseHandle(handle, None);
            }
            return Self {
                handle: HANDLE::default(),
                guids,
            };
        }

        tracing::info!(
            interfaces = guids.len(),
            "enabled Windows WLAN Media Streaming Mode (reduced Wi-Fi background scan jitter)"
        );
        Self { handle, guids }
    }
}

#[cfg(target_os = "windows")]
impl Drop for WifiLowLatencyGuard {
    fn drop(&mut self) {
        if self.handle.is_invalid() {
            return;
        }
        use std::ffi::c_void;
        use windows::Win32::NetworkManagement::WiFi::{
            WlanCloseHandle, WlanSetInterface, wlan_intf_opcode_media_streaming_mode,
        };
        let disable: u32 = 0;
        for guid in &self.guids {
            // SAFETY: Restores normal power/scan behavior and closes our `WlanOpenHandle`.
            unsafe {
                let _ = WlanSetInterface(
                    self.handle,
                    guid,
                    wlan_intf_opcode_media_streaming_mode,
                    std::mem::size_of::<u32>() as u32,
                    (&raw const disable).cast::<c_void>(),
                    None,
                );
            }
        }
        // SAFETY: `self.handle` was opened by `WlanOpenHandle` and has not been closed yet.
        unsafe {
            let _ = WlanCloseHandle(self.handle, None);
        }
    }
}

pub struct DaemonArgs {
    pub version: bool,
    pub check: bool,
    pub listen_port: u16,
    pub udp_port: u16,
    pub display_name: String,
    pub connect: Option<SocketAddr>,
    pub ephemeral: bool,
    pub pair: bool,
    pub forward: bool,
    pub clipboard_enabled: Option<bool>,
    pub unified_alt_tab: Option<bool>,
    pub parent_pid: Option<u32>,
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
            clipboard_enabled: None,
            unified_alt_tab: None,
            parent_pid: None,
        }
    }
}

impl DaemonArgs {
    /// Parses CLI arguments for daemon execution (from standalone or `yestkvm --daemon`).
    pub fn parse_from<I, S>(iter: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut cfg = Self::default();
        let mut args = iter.into_iter().map(Into::into);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--version" | "-V" => cfg.version = true,
                "--check" => cfg.check = true,
                "--ephemeral" => cfg.ephemeral = true,
                "--pair" => cfg.pair = true,
                "--forward" => cfg.forward = true,
                "--no-clipboard" => cfg.clipboard_enabled = Some(false),
                "--unified-alt-tab" => cfg.unified_alt_tab = Some(true),
                "--no-unified-alt-tab" => cfg.unified_alt_tab = Some(false),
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
                "--parent-pid" => {
                    let raw = args.next().ok_or("--parent-pid requires a PID")?;
                    cfg.parent_pid = Some(
                        raw.parse()
                            .map_err(|_| format!("invalid parent pid: {raw}"))?,
                    );
                }
                other => return Err(format!("unknown argument: {other}")),
            }
        }
        Ok(cfg)
    }
}

/// Lifetime handle for an in-process embedded KVM daemon spawned by the single-binary GUI.
pub struct EmbeddedDaemonHandle {
    shutdown_flag: Arc<AtomicBool>,
    shutdown: Arc<Notify>,
    worker: Option<JoinHandle<()>>,
}

impl EmbeddedDaemonHandle {
    /// Signals graceful shutdown (disconnects active peer, removes hooks/timers) and waits.
    pub fn stop(&mut self) {
        self.shutdown_flag.store(true, Ordering::Release);
        self.shutdown.notify_waiters();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for EmbeddedDaemonHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Spawns the KVM daemon runtime in a dedicated background thread inside the current process.
pub fn spawn_embedded_daemon(args: DaemonArgs) -> EmbeddedDaemonHandle {
    let shutdown_flag = Arc::new(AtomicBool::new(false));
    let shutdown = Arc::new(Notify::new());
    let flag_bg = Arc::clone(&shutdown_flag);
    let shutdown_bg = Arc::clone(&shutdown);

    let worker = std::thread::Builder::new()
        .name("yestkvm-daemon".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("build Tokio runtime");
            rt.block_on(async_main(args, flag_bg, shutdown_bg));
        })
        .expect("spawn embedded yestkvm-daemon thread");

    EmbeddedDaemonHandle {
        shutdown_flag,
        shutdown,
        worker: Some(worker),
    }
}

/// Runs the KVM daemon synchronously in the current thread (handles `--version` / `--check`).
pub fn run_daemon_blocking(args: DaemonArgs) {
    if args.version {
        println!("yestkvm-daemon {VERSION}");
        return;
    }

    #[cfg(target_os = "windows")]
    enable_daemon_dpi_awareness();

    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init();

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

    rt.block_on(async_main(
        args,
        Arc::new(AtomicBool::new(false)),
        Arc::new(Notify::new()),
    ));
}

/// Entrypoint for standalone `yestkvm-daemon` CLI invocations.
pub fn run_cli_main() {
    let args = match DaemonArgs::parse_from(std::env::args().skip(1)) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };
    run_daemon_blocking(args);
}

fn default_host_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "yestkvm-node".into())
}

fn push_unique_v4(out: &mut Vec<String>, ip: IpAddr) {
    if let IpAddr::V4(v4) = ip
        && !v4.is_loopback()
        && !v4.is_unspecified()
        && !v4.is_link_local()
    {
        let s = v4.to_string();
        if !out.contains(&s) {
            out.push(s);
        }
    }
}

/// Discovers non-loopback local IPv4 addresses without elevated privileges so the UI can
/// show this PC's LAN address cleanly during manual pairing.
fn detect_local_ipv4_addrs() -> Vec<String> {
    let mut addrs = Vec::new();
    for probe in [
        "192.168.1.1:80",
        "10.0.0.1:80",
        "172.16.0.1:80",
        "8.8.8.8:80",
    ] {
        if let Ok(sock) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
            && sock.connect(probe).is_ok()
            && let Ok(local) = sock.local_addr()
        {
            push_unique_v4(&mut addrs, local.ip());
        }
    }
    let host = default_host_name();
    if let Ok(resolved) = (host.as_str(), 0u16).to_socket_addrs() {
        for sa in resolved {
            push_unique_v4(&mut addrs, sa.ip());
        }
    }
    if addrs.is_empty() {
        addrs.push("127.0.0.1".into());
    }
    addrs
}

/// Parses either `<ip>:<port>` or bare `<ip>` (defaulting to `default_port`).
fn parse_peer_endpoint(raw: &str, default_port: u16) -> Result<SocketAddr, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("endpoint cannot be empty".into());
    }
    if let Ok(addr) = trimmed.parse::<SocketAddr>() {
        return Ok(addr);
    }
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, default_port));
    }
    if let Ok(mut resolved) = (trimmed, default_port).to_socket_addrs()
        && let Some(first) = resolved.find(|a| a.is_ipv4()).or_else(|| resolved.next())
    {
        return Ok(first);
    }
    Err(format!(
        "invalid peer address '{trimmed}' (expected IP or IP:PORT)"
    ))
}

/// Exercises Phase 0–1B trait contracts cleanly without installing global OS hooks.
pub fn verify_self_check() -> Result<usize, String> {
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
        thumbnail_hash: None,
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

fn create_platform_clipboard() -> Box<dyn crate::ClipboardProvider> {
    #[cfg(target_os = "windows")]
    {
        Box::new(crate::WindowsClipboardProvider::new())
    }
    #[cfg(not(target_os = "windows"))]
    {
        Box::new(MockClipboardProvider::default())
    }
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
    SetUnifiedAltTab {
        enabled: bool,
        reply: oneshot::Sender<DaemonConfigSummary>,
    },
    SetMouseScale {
        dpi_scaling_enabled: bool,
        sensitivity_pct: u16,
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
    ProbeLatency,
    PanicReclaim,
    Disconnect,
}

enum StandbyCommand {
    Connect(SocketAddr),
}

struct PendingPairingState {
    info: PendingPairingInfo,
    decision_tx: Option<flume::Sender<bool>>,
}

type CachedRgba = (u32, u32, Vec<u8>);
type ImageCacheMap = Arc<Mutex<HashMap<[u8; 32], CachedRgba>>>;

struct IpcSnapshotState {
    local_peer_id: PeerId,
    local_addresses: Vec<String>,
    connection_status: String,
    connected_peer: Option<PeerId>,
    connected_peer_name: Option<String>,
    active_peer: Option<PeerId>,
    windows: Vec<WindowInfo>,
    monitors: Vec<PeerMonitorItem>,
    links: Vec<MonitorLink>,
    discovered_peers: Vec<DiscoveredPeerItem>,
    manual_peers: Vec<SocketAddr>,
    pending_pairing: Option<PendingPairingState>,
    last_error: Option<String>,
    config: DaemonConfigSummary,
    diagnostics: DiagnosticsSnapshot,
    preferred_edge: Option<ScreenEdge>,
    ephemeral: bool,
    standby_image_cache: ImageCacheMap,
    last_connected_addr: Option<SocketAddr>,
    user_disconnected: bool,
    cmd_tx: Option<mpsc::Sender<DaemonCommand>>,
    standby_tx: Option<mpsc::Sender<StandbyCommand>>,
}

impl IpcSnapshotState {
    fn new(
        local_peer_id: PeerId,
        local_addresses: Vec<String>,
        config: DaemonConfigSummary,
        preferred_edge: Option<ScreenEdge>,
        ephemeral: bool,
    ) -> Self {
        Self {
            local_peer_id,
            local_addresses,
            connection_status: "Initializing listener...".into(),
            connected_peer: None,
            connected_peer_name: None,
            active_peer: None,
            windows: Vec::new(),
            monitors: Vec::new(),
            links: Vec::new(),
            discovered_peers: Vec::new(),
            manual_peers: Vec::new(),
            pending_pairing: None,
            last_error: None,
            config,
            diagnostics: DiagnosticsSnapshot::default(),
            preferred_edge,
            ephemeral,
            standby_image_cache: Arc::new(Mutex::new(HashMap::new())),
            last_connected_addr: None,
            user_disconnected: false,
            cmd_tx: None,
            standby_tx: None,
        }
    }
}

fn persist_state_prefs(state_ref: &Arc<Mutex<IpcSnapshotState>>) {
    let (ephemeral, prefs) = {
        let guard = state_ref.lock().expect("ipc snapshot mutex");
        (
            guard.ephemeral,
            PersistedPrefs {
                unified_alt_tab: guard.config.unified_alt_tab,
                clipboard_enabled: guard.config.clipboard_enabled,
                preferred_edge: guard.preferred_edge,
                dpi_scaling_enabled: guard.config.dpi_scaling_enabled,
                mouse_sensitivity_pct: guard.config.mouse_sensitivity_pct,
            },
        )
    };
    save_persisted_prefs(ephemeral, &prefs);
}

fn collect_peer_summaries(state: &IpcSnapshotState, store: &dyn SecretStore) -> Vec<PeerSummary> {
    let active = state.connected_peer;
    let pinned = PinnedPeerStore::load_all(store).unwrap_or_default();
    let mut peers: Vec<PeerSummary> = pinned
        .into_iter()
        .map(|p| {
            let display_name = if active == Some(p.peer_id) {
                state.connected_peer_name.clone().unwrap_or(p.display_name)
            } else {
                p.display_name
            };
            PeerSummary {
                connected: active == Some(p.peer_id),
                peer_id: p.peer_id,
                display_name,
            }
        })
        .collect();
    if let Some(active_id) = active
        && !peers.iter().any(|p| p.peer_id == active_id)
    {
        peers.push(PeerSummary {
            peer_id: active_id,
            display_name: state
                .connected_peer_name
                .clone()
                .unwrap_or_else(|| format!("peer-{}", active_id.short_hex())),
            connected: true,
        });
    }
    peers
}

fn build_setup_state(state: &IpcSnapshotState, store: &dyn SecretStore) -> SetupStateSnapshot {
    let paired_peers = collect_peer_summaries(state, store);
    let connected_peer = state.connected_peer.map(|id| PeerSummary {
        peer_id: id,
        display_name: state
            .connected_peer_name
            .clone()
            .or_else(|| {
                paired_peers
                    .iter()
                    .find(|p| p.peer_id == id)
                    .map(|p| p.display_name.clone())
            })
            .unwrap_or_else(|| format!("peer-{}", id.short_hex())),
        connected: true,
    });

    SetupStateSnapshot {
        local_peer_id: state.local_peer_id,
        display_name: state.config.display_name.clone(),
        local_addresses: state.local_addresses.clone(),
        listen_port: state.config.listen_port,
        udp_port: state.config.udp_port,
        network_profile: state.config.network_profile.clone(),
        clipboard_enabled: state.config.clipboard_enabled,
        unified_alt_tab: state.config.unified_alt_tab,
        dpi_scaling_enabled: state.config.dpi_scaling_enabled,
        mouse_sensitivity_pct: state.config.mouse_sensitivity_pct,
        connection_status: state.connection_status.clone(),
        connected_peer,
        pending_pairing: state.pending_pairing.as_ref().map(|p| p.info.clone()),
        discovered_peers: state.discovered_peers.clone(),
        paired_peers,
        monitors: state.monitors.clone(),
        links: state.links.clone(),
        last_error: state.last_error.clone(),
        diagnostics: state.diagnostics.clone(),
    }
}

fn spawn_local_ipc_server(
    ipc_state: Arc<Mutex<IpcSnapshotState>>,
    store: Arc<Mutex<Box<dyn SecretStore>>>,
    overlay_bcast: broadcast::Sender<OverlayIpcEvent>,
    shutdown_flag: Arc<AtomicBool>,
    shutdown: Arc<Notify>,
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
                    let overlay_tx_bcast = overlay_bcast.clone();
                    let mut overlay_rx = overlay_bcast.subscribe();
                    let shutdown_flag_srv = Arc::clone(&shutdown_flag);
                    let shutdown_srv = Arc::clone(&shutdown);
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
                                            peer_count: usize::from(guard.connected_peer.is_some()),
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
                                Ok(IpcRequest::GetSetupState) => {
                                    let snapshot = {
                                        let guard = state_ref.lock().expect("ipc snapshot mutex");
                                        let store_guard =
                                            store_ref.lock().expect("secret store mutex");
                                        build_setup_state(&guard, store_guard.as_ref())
                                    };
                                    let _ = conn
                                        .send(&IpcResponse::SetupState(Box::new(snapshot)))
                                        .await;
                                }
                                Ok(IpcRequest::ProbeLatency) => {
                                    let cmd_tx = {
                                        state_ref.lock().expect("ipc snapshot mutex").cmd_tx.clone()
                                    };
                                    let resp = if let Some(tx) = cmd_tx {
                                        let _ = tx.send(DaemonCommand::ProbeLatency).await;
                                        IpcResponse::Ok {
                                            message: "Sent live ping probe to peer.".into(),
                                        }
                                    } else {
                                        IpcResponse::Error(
                                            "Connect to a peer first to measure ping/latency."
                                                .into(),
                                        )
                                    };
                                    let _ = conn.send(&resp).await;
                                }
                                Ok(IpcRequest::PanicReclaim) => {
                                    let cmd_tx = {
                                        state_ref.lock().expect("ipc snapshot mutex").cmd_tx.clone()
                                    };
                                    if let Some(tx) = cmd_tx {
                                        let _ = tx.send(DaemonCommand::PanicReclaim).await;
                                    }
                                    let _ = conn
                                        .send(&IpcResponse::Ok {
                                            message: "Reclaimed mouse & keyboard focus on This PC."
                                                .into(),
                                        })
                                        .await;
                                }
                                Ok(IpcRequest::ShowMainWindow) => {
                                    let msg = if overlay_tx_bcast.receiver_count() > 0 {
                                        let _ =
                                            overlay_tx_bcast.send(OverlayIpcEvent::ShowSettings);
                                        "shown"
                                    } else {
                                        "headless"
                                    };
                                    let _ = conn
                                        .send(&IpcResponse::Ok {
                                            message: msg.into(),
                                        })
                                        .await;
                                }
                                Ok(IpcRequest::ConnectPeer { endpoint }) => {
                                    let (default_port, active, standby_tx) = {
                                        let mut guard =
                                            state_ref.lock().expect("ipc snapshot mutex");
                                        guard.last_error = None;
                                        (
                                            guard.config.listen_port,
                                            guard.cmd_tx.is_some(),
                                            guard.standby_tx.clone(),
                                        )
                                    };
                                    let resp = if active {
                                        IpcResponse::Error(
                                            "Already connected to a peer; disconnect first.".into(),
                                        )
                                    } else {
                                        match parse_peer_endpoint(&endpoint, default_port) {
                                            Ok(addr) => {
                                                if let Some(tx) = standby_tx {
                                                    if tx
                                                        .send(StandbyCommand::Connect(addr))
                                                        .await
                                                        .is_ok()
                                                    {
                                                        {
                                                            let mut guard = state_ref
                                                                .lock()
                                                                .expect("ipc snapshot mutex");
                                                            guard.connection_status =
                                                                format!("Connecting to {addr}...");
                                                        }
                                                        IpcResponse::Ok {
                                                            message: format!(
                                                                "Connecting to {addr}..."
                                                            ),
                                                        }
                                                    } else {
                                                        IpcResponse::Error(
                                                            "Daemon standby loop unavailable"
                                                                .into(),
                                                        )
                                                    }
                                                } else {
                                                    IpcResponse::Error(
                                                        "Connection initiation only available in standby mode"
                                                            .into(),
                                                    )
                                                }
                                            }
                                            Err(msg) => IpcResponse::Error(msg),
                                        }
                                    };
                                    let _ = conn.send(&resp).await;
                                }
                                Ok(IpcRequest::DisconnectPeer) => {
                                    let cmd_tx = {
                                        let mut guard =
                                            state_ref.lock().expect("ipc snapshot mutex");
                                        guard.user_disconnected = true;
                                        guard.last_connected_addr = None;
                                        guard.cmd_tx.clone()
                                    };
                                    if let Some(tx) = cmd_tx {
                                        let _ = tx.send(DaemonCommand::Disconnect).await;
                                        let _ = conn
                                            .send(&IpcResponse::Ok {
                                                message: "Disconnecting active session...".into(),
                                            })
                                            .await;
                                    } else {
                                        let _ = conn
                                            .send(&IpcResponse::Ok {
                                                message: "No active peer connection.".into(),
                                            })
                                            .await;
                                    }
                                }
                                Ok(IpcRequest::RespondPairing { peer_id, approve }) => {
                                    let (decision_tx, matched) = {
                                        let mut guard =
                                            state_ref.lock().expect("ipc snapshot mutex");
                                        if let Some(pending) = guard.pending_pairing.as_mut()
                                            && pending.info.peer_id == peer_id
                                        {
                                            let tx = pending.decision_tx.take();
                                            if approve {
                                                guard.connection_status =
                                                    "Pairing approved — completing Noise session..."
                                                        .into();
                                            } else {
                                                guard.connection_status =
                                                    "Pairing rejected.".into();
                                            }
                                            (tx, true)
                                        } else {
                                            (None, false)
                                        }
                                    };
                                    if let Some(tx) = decision_tx {
                                        let _ = tx.send(approve);
                                        let _ = conn
                                            .send(&IpcResponse::Ok {
                                                message: if approve {
                                                    "Pairing approved".into()
                                                } else {
                                                    "Pairing rejected".into()
                                                },
                                            })
                                            .await;
                                    } else if matched {
                                        let _ = conn
                                            .send(&IpcResponse::Error(
                                                "Pairing request already answered".into(),
                                            ))
                                            .await;
                                    } else {
                                        let _ = conn
                                            .send(&IpcResponse::Error(
                                                "No matching pending pairing request".into(),
                                            ))
                                            .await;
                                    }
                                }
                                Ok(IpcRequest::SetClipboardEnabled { enabled }) => {
                                    let (cmd_tx, cfg) = {
                                        let mut guard =
                                            state_ref.lock().expect("ipc snapshot mutex");
                                        guard.config.clipboard_enabled = enabled;
                                        (guard.cmd_tx.clone(), guard.config.clone())
                                    };
                                    persist_state_prefs(&state_ref);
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
                                Ok(IpcRequest::SetUnifiedAltTab { enabled }) => {
                                    let (cmd_tx, cfg) = {
                                        let mut guard =
                                            state_ref.lock().expect("ipc snapshot mutex");
                                        guard.config.unified_alt_tab = enabled;
                                        (guard.cmd_tx.clone(), guard.config.clone())
                                    };
                                    persist_state_prefs(&state_ref);
                                    if let Some(tx) = cmd_tx {
                                        let (reply_tx, reply_rx) = oneshot::channel();
                                        if tx
                                            .send(DaemonCommand::SetUnifiedAltTab {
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
                                Ok(IpcRequest::SetMouseScale {
                                    dpi_scaling_enabled,
                                    sensitivity_pct,
                                }) => {
                                    let clamped = sensitivity_pct.clamp(25, 300);
                                    let (cmd_tx, cfg) = {
                                        let mut guard =
                                            state_ref.lock().expect("ipc snapshot mutex");
                                        guard.config.dpi_scaling_enabled = dpi_scaling_enabled;
                                        guard.config.mouse_sensitivity_pct = clamped;
                                        (guard.cmd_tx.clone(), guard.config.clone())
                                    };
                                    persist_state_prefs(&state_ref);
                                    if let Some(tx) = cmd_tx {
                                        let (reply_tx, reply_rx) = oneshot::channel();
                                        if tx
                                            .send(DaemonCommand::SetMouseScale {
                                                dpi_scaling_enabled,
                                                sensitivity_pct: clamped,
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
                                Ok(IpcRequest::Shutdown) => {
                                    shutdown_flag_srv.store(true, Ordering::Release);
                                    shutdown_srv.notify_waiters();
                                    let _ = conn
                                        .send(&IpcResponse::Ok {
                                            message: "shutting down".into(),
                                        })
                                        .await;
                                }
                                Ok(IpcRequest::ListWindows { filter }) => {
                                    let (
                                        cached_windows,
                                        local_peer_id,
                                        display_name,
                                        standby_cache,
                                    ) = {
                                        let guard = state_ref.lock().expect("ipc snapshot mutex");
                                        (
                                            guard.windows.clone(),
                                            guard.local_peer_id,
                                            guard.config.display_name.clone(),
                                            Arc::clone(&guard.standby_image_cache),
                                        )
                                    };
                                    let windows = if cached_windows.is_empty() {
                                        tokio::task::spawn_blocking(move || {
                                            let mgr = create_platform_window_mgr(
                                                local_peer_id,
                                                &display_name,
                                            );
                                            let mut list = mgr.list_windows().unwrap_or_default();
                                            let mut imgs = HashMap::new();
                                            for (idx, win) in list.iter_mut().enumerate() {
                                                if let Ok(Some(bmp)) =
                                                    mgr.extract_icon(win.window_id)
                                                {
                                                    let blob = encode_icon_blob(&bmp);
                                                    let hash = IconCache::compute_hash(&blob);
                                                    win.icon_hash = Some(hash);
                                                    imgs.insert(
                                                        hash,
                                                        (bmp.width, bmp.height, bmp.rgba),
                                                    );
                                                }
                                                if idx < 12
                                                    && let Ok(Some(thumb)) = mgr.capture_thumbnail(
                                                        win.window_id,
                                                        204,
                                                        116,
                                                    )
                                                    && let Some(blob) =
                                                        encode_thumbnail_blob(&thumb)
                                                {
                                                    let hash = IconCache::compute_hash(&blob);
                                                    win.thumbnail_hash = Some(hash);
                                                    imgs.insert(
                                                        hash,
                                                        (thumb.width, thumb.height, thumb.rgba),
                                                    );
                                                }
                                            }
                                            *standby_cache
                                                .lock()
                                                .expect("standby image cache mutex") = imgs;
                                            list
                                        })
                                        .await
                                        .unwrap_or_default()
                                    } else {
                                        cached_windows
                                    };
                                    let needle = filter.to_ascii_lowercase();
                                    let filtered: Vec<WindowInfo> = windows
                                        .into_iter()
                                        .filter(|w| {
                                            needle.is_empty()
                                                || w.title.to_ascii_lowercase().contains(&needle)
                                                || w.app_name.to_ascii_lowercase().contains(&needle)
                                        })
                                        .collect();
                                    let _ = conn.send(&IpcResponse::Windows(filtered)).await;
                                }
                                Ok(IpcRequest::FocusWindow { peer_id, window_id }) => {
                                    let (cmd_tx, local_peer_id, display_name) = {
                                        let guard = state_ref.lock().expect("ipc snapshot mutex");
                                        (
                                            guard.cmd_tx.clone(),
                                            guard.local_peer_id,
                                            guard.config.display_name.clone(),
                                        )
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
                                    } else if peer_id == local_peer_id {
                                        let outcome = match create_platform_window_mgr(
                                            local_peer_id,
                                            &display_name,
                                        )
                                        .focus_window(window_id)
                                        {
                                            Ok(FocusResult::Focused) => FocusOutcome::Focused,
                                            Ok(FocusResult::ElevatedDenied) => {
                                                FocusOutcome::ElevatedDenied
                                            }
                                            Ok(FocusResult::CrossSpacePending) => {
                                                FocusOutcome::CrossSpacePending
                                            }
                                            Ok(FocusResult::NotFound) | Err(_) => {
                                                FocusOutcome::NotFound
                                            }
                                        };
                                        IpcResponse::FocusOutcome(outcome)
                                    } else {
                                        IpcResponse::FocusOutcome(FocusOutcome::NotFound)
                                    };
                                    let _ = conn.send(&resp).await;
                                }
                                Ok(IpcRequest::ListPeers) => {
                                    let peers = {
                                        let guard = state_ref.lock().expect("ipc snapshot mutex");
                                        let store_guard =
                                            store_ref.lock().expect("secret store mutex");
                                        collect_peer_summaries(&guard, store_guard.as_ref())
                                    };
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
                                        guard.preferred_edge = Some(link.source_edge);
                                        guard.links.retain(|existing| {
                                            !(existing.source_peer == link.source_peer
                                                && existing.source_monitor_id
                                                    == link.source_monitor_id
                                                && existing.source_edge == link.source_edge)
                                        });
                                        guard.links.push(link.clone());
                                        guard.cmd_tx.clone()
                                    };
                                    persist_state_prefs(&state_ref);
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
                                    let default_port = {
                                        state_ref
                                            .lock()
                                            .expect("ipc snapshot mutex")
                                            .config
                                            .listen_port
                                    };
                                    let resp = match parse_peer_endpoint(&endpoint, default_port) {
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
                                        Err(e) => IpcResponse::Error(e),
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
                                        Ok(true) => {
                                            let mut guard =
                                                state_ref.lock().expect("ipc snapshot mutex");
                                            guard.user_disconnected = true;
                                            guard.last_connected_addr = None;
                                            IpcResponse::Ok {
                                                message: format!(
                                                    "unpaired peer {}",
                                                    peer_id.short_hex()
                                                ),
                                            }
                                        }
                                        Ok(false) => IpcResponse::Error(format!(
                                            "peer {} not found in keystore",
                                            peer_id.short_hex()
                                        )),
                                        Err(e) => IpcResponse::Error(format!("unpair failed: {e}")),
                                    };
                                    let _ = conn.send(&resp).await;
                                }
                                Ok(IpcRequest::GetIcon { hash }) => {
                                    let (cmd_tx, standby_cache) = {
                                        let guard = state_ref.lock().expect("ipc snapshot mutex");
                                        (
                                            guard.cmd_tx.clone(),
                                            Arc::clone(&guard.standby_image_cache),
                                        )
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
                                    } else if let Some((width, height, rgba)) = standby_cache
                                        .lock()
                                        .expect("standby image cache mutex")
                                        .get(&hash)
                                        .cloned()
                                    {
                                        icon_resp = IpcResponse::Icon {
                                            hash,
                                            width,
                                            height,
                                            rgba,
                                        };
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

async fn async_main(args: DaemonArgs, shutdown_flag: Arc<AtomicBool>, shutdown: Arc<Notify>) {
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

    let prefs = load_persisted_prefs(args.ephemeral);
    let effective_clipboard = args.clipboard_enabled.unwrap_or(prefs.clipboard_enabled);
    let effective_unified = args.unified_alt_tab.unwrap_or(prefs.unified_alt_tab);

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
        clipboard = effective_clipboard,
        unified_alt_tab = effective_unified,
        profile = ?profile,
        "yestkvm-daemon starting"
    );

    let local_addresses = detect_local_ipv4_addrs();
    let daemon_cfg = DaemonConfigSummary {
        display_name: args.display_name.clone(),
        listen_port: args.listen_port,
        udp_port: args.udp_port,
        clipboard_enabled: effective_clipboard,
        unified_alt_tab: effective_unified,
        network_profile: format!("{profile:?}"),
        dpi_scaling_enabled: prefs.dpi_scaling_enabled,
        mouse_sensitivity_pct: prefs.mouse_sensitivity_pct.clamp(25, 300),
    };
    let mut initial_state = IpcSnapshotState::new(
        local_peer_id,
        local_addresses,
        daemon_cfg.clone(),
        prefs.preferred_edge,
        args.ephemeral,
    );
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
        Arc::clone(&shutdown_flag),
        Arc::clone(&shutdown),
    );

    let (overlay_tx, overlay_rx) = flume::unbounded::<OverlayIpcEvent>();
    std::thread::spawn(move || {
        while let Ok(ev) = overlay_rx.recv() {
            let _ = overlay_bcast_tx.send(ev);
        }
    });

    let mut discovery = MdnsPeerDiscovery::new(local_peer_id);
    if let Ok(disc_rx) = discovery.start(&args.display_name, args.listen_port, args.udp_port) {
        let disc_ipc = Arc::clone(&ipc_state);
        std::thread::spawn(move || {
            while let Ok(ev) = disc_rx.recv() {
                match ev {
                    DiscoveryEvent::PeerFound(ep) => {
                        if ep.peer_id == local_peer_id {
                            continue;
                        }
                        if let Some(ip_addr) = ep
                            .addrs
                            .iter()
                            .find(|a| a.is_ipv4())
                            .or_else(|| ep.addrs.first())
                            .map(|a| SocketAddr::new(a.ip(), ep.control_port))
                        {
                            let mut guard = disc_ipc.lock().expect("ipc snapshot mutex");
                            guard.discovered_peers.retain(|d| d.peer_id != ep.peer_id);
                            guard.discovered_peers.push(DiscoveredPeerItem {
                                peer_id: ep.peer_id,
                                display_name: ep.display_name,
                                endpoint: ip_addr.to_string(),
                            });
                        }
                    }
                    DiscoveryEvent::PeerRemoved(id) => {
                        let mut guard = disc_ipc.lock().expect("ipc snapshot mutex");
                        guard.discovered_peers.retain(|d| d.peer_id != id);
                    }
                    DiscoveryEvent::NetworkProfileChanged(new_profile) => {
                        let mut guard = disc_ipc.lock().expect("ipc snapshot mutex");
                        guard.config.network_profile = format!("{new_profile:?}");
                    }
                }
            }
        });
    }

    let config = HybridConfig {
        network_quality: NetworkQuality::Ethernet,
        ..HybridConfig::default()
    };

    if let Some(target_addr) = args.connect {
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
                        display_name: target_addr.to_string(),
                    },
                );
                true
            } else {
                false
            }
        }));
        match HybridSession::connect_pairing(
            target_addr,
            udp_bind,
            &identity.keypair,
            &args.display_name,
            policy,
            config,
        )
        .await
        {
            Ok(session) => {
                run_active_session(
                    session,
                    local_peer_id,
                    &args,
                    config,
                    &overlay_tx,
                    &ipc_state,
                    &store,
                    &shutdown_flag,
                    &shutdown,
                )
                .await;
            }
            Err(err) => {
                tracing::error!(%err, %target_addr, "failed connecting to peer");
                if let Ok(mut guard) = ipc_state.lock() {
                    guard.last_error = Some(format!("Connect to {target_addr} failed: {err}"));
                }
            }
        }
    } else {
        let tcp_bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), args.listen_port);
        let udp_bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), args.udp_port);
        let listener = match HybridListener::bind(
            tcp_bind,
            udp_bind,
            identity.keypair.clone(),
            &args.display_name,
            config,
        )
        .await
        {
            Ok(l) => l,
            Err(err) => {
                tracing::error!(%err, port = args.listen_port, "failed to bind HybridListener");
                if let Ok(mut guard) = ipc_state.lock() {
                    guard.last_error = Some(format!(
                        "Failed to bind TCP {} / UDP {}: {err}",
                        args.listen_port, args.udp_port
                    ));
                    guard.connection_status =
                        "Port busy — another yestkvm instance may be running".into();
                }
                if !shutdown_flag.load(Ordering::Acquire) {
                    shutdown.notified().await;
                }
                let _ = discovery.stop();
                return;
            }
        };

        let (standby_tx, mut standby_rx) = mpsc::channel::<StandbyCommand>(16);
        {
            let mut guard = ipc_state.lock().expect("ipc snapshot mutex");
            guard.standby_tx = Some(standby_tx);
            guard.connection_status =
                "Ready — Select a discovered PC or accept an incoming request".into();
        }

        let mut reconnect_backoff = Duration::from_secs(2);
        let mut next_reconnect_at: Option<tokio::time::Instant> = None;

        loop {
            if shutdown_flag.load(Ordering::Acquire) {
                break;
            }
            let reconnect_target = {
                let guard = ipc_state.lock().expect("ipc snapshot mutex");
                (!guard.user_disconnected)
                    .then_some(guard.last_connected_addr)
                    .flatten()
            };
            if let Some(addr) = reconnect_target {
                if next_reconnect_at.is_none() {
                    next_reconnect_at = Some(tokio::time::Instant::now() + reconnect_backoff);
                    let mut guard = ipc_state.lock().expect("ipc snapshot mutex");
                    guard.connection_status = format!(
                        "Reconnecting to {addr} in {}s...",
                        reconnect_backoff.as_secs()
                    );
                }
            } else {
                next_reconnect_at = None;
                reconnect_backoff = Duration::from_secs(2);
            }

            let session_opt = {
                let store_acc = Arc::clone(&store);
                let ipc_acc = Arc::clone(&ipc_state);
                let auto_pair = args.pair;
                let responder_policy = PeerAuthPolicy::TofuPairing(Arc::new(
                    move |local_pub, remote_pub| {
                        let remote_id = PeerId::from_bytes(*remote_pub);
                        {
                            let guard = store_acc.lock().expect("secret store mutex");
                            if PinnedPeerStore::is_pinned(guard.as_ref(), &remote_id)
                                .unwrap_or(false)
                            {
                                return true;
                            }
                        }
                        let code = TofuVerificationCode::derive(local_pub, remote_pub).to_string();
                        tracing::info!(tofu_code = %code, peer = %remote_id.short_hex(), "incoming TOFU pairing request");
                        if auto_pair {
                            return true;
                        }

                        let (decision_tx, decision_rx) = flume::bounded::<bool>(1);
                        {
                            let mut guard = ipc_acc.lock().expect("ipc snapshot mutex");
                            guard.last_error = None;
                            guard.connection_status =
                                format!("Incoming pairing approval needed ({code})");
                            guard.pending_pairing = Some(PendingPairingState {
                                info: PendingPairingInfo {
                                    peer_id: remote_id,
                                    display_name: format!("PC {}", remote_id.short_hex()),
                                    tofu_code: code.clone(),
                                    incoming: true,
                                },
                                decision_tx: Some(decision_tx),
                            });
                        }

                        let approved = tokio::task::block_in_place(|| {
                            decision_rx
                                .recv_timeout(Duration::from_secs(60))
                                .unwrap_or(false)
                        });
                        {
                            let mut guard = ipc_acc.lock().expect("ipc snapshot mutex");
                            guard.pending_pairing = None;
                            if !approved {
                                guard.last_error =
                                    Some("Incoming pairing rejected or timed out.".into());
                            }
                        }
                        approved
                    },
                ));

                tokio::select! {
                    () = shutdown.notified() => None,
                    () = async {
                        match next_reconnect_at {
                            Some(deadline) => tokio::time::sleep_until(deadline).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        next_reconnect_at = None;
                        if let Some(target_addr) = reconnect_target {
                            let udp_bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
                            let store_reconn = Arc::clone(&store);
                            let policy = PeerAuthPolicy::TofuPairing(Arc::new(move |_, remote_pub| {
                                let remote_id = PeerId::from_bytes(*remote_pub);
                                let guard = store_reconn.lock().expect("secret store mutex");
                                PinnedPeerStore::is_pinned(guard.as_ref(), &remote_id).unwrap_or(false)
                            }));
                            match tokio::time::timeout(
                                Duration::from_secs(3),
                                HybridSession::connect_pairing(
                                    target_addr,
                                    udp_bind,
                                    &identity.keypair,
                                    &args.display_name,
                                    policy,
                                    config,
                                ),
                            )
                            .await
                            {
                                Ok(Ok(sess)) => {
                                    reconnect_backoff = Duration::from_secs(2);
                                    Some(sess)
                                }
                                Ok(Err(_)) | Err(_) => {
                                    reconnect_backoff =
                                        (reconnect_backoff * 2).min(Duration::from_secs(15));
                                    next_reconnect_at =
                                        Some(tokio::time::Instant::now() + reconnect_backoff);
                                    None
                                }
                            }
                        } else {
                            None
                        }
                    }
                    accept_res = listener.accept(responder_policy) => {
                        match accept_res {
                            Ok(sess) => {
                                reconnect_backoff = Duration::from_secs(2);
                                next_reconnect_at = None;
                                Some(sess)
                            }
                            Err(err) => {
                                tracing::warn!(%err, "incoming connection failed");
                                let mut guard = ipc_state.lock().expect("ipc snapshot mutex");
                                guard.pending_pairing = None;
                                guard.last_error = Some(format!("Incoming connection failed: {err}"));
                                guard.connection_status =
                                    "Ready — Waiting or select a PC to connect".into();
                                None
                            }
                        }
                    }
                    Some(cmd) = standby_rx.recv() => {
                        next_reconnect_at = None;
                        reconnect_backoff = Duration::from_secs(2);
                        match cmd {
                            StandbyCommand::Connect(target_addr) => {
                                let udp_bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
                                let ipc_init = Arc::clone(&ipc_state);
                                let store_init = Arc::clone(&store);
                                {
                                    let mut guard = ipc_init.lock().expect("ipc snapshot mutex");
                                    guard.user_disconnected = false;
                                }
                                let policy = PeerAuthPolicy::TofuPairing(Arc::new(move |local_pub, remote_pub| {
                                    let remote_id = PeerId::from_bytes(*remote_pub);
                                    let already_pinned = {
                                        let guard = store_init.lock().expect("secret store mutex");
                                        PinnedPeerStore::is_pinned(guard.as_ref(), &remote_id).unwrap_or(false)
                                    };
                                    let code = TofuVerificationCode::derive(local_pub, remote_pub).to_string();
                                    let mut guard = ipc_init.lock().expect("ipc snapshot mutex");
                                    if already_pinned {
                                        guard.connection_status =
                                            format!("Reconnecting to pinned peer {}...", remote_id.short_hex());
                                    } else {
                                        guard.connection_status =
                                            format!("Verify code {code} on {target_addr}...");
                                        guard.pending_pairing = Some(PendingPairingState {
                                            info: PendingPairingInfo {
                                                peer_id: remote_id,
                                                display_name: target_addr.to_string(),
                                                tofu_code: code,
                                                incoming: false,
                                            },
                                            decision_tx: None,
                                        });
                                    }
                                    true
                                }));

                                let connect_res = tokio::time::timeout(
                                    Duration::from_secs(65),
                                    HybridSession::connect_pairing(
                                        target_addr,
                                        udp_bind,
                                        &identity.keypair,
                                        &args.display_name,
                                        policy,
                                        config,
                                    ),
                                )
                                .await;

                                match connect_res {
                                    Ok(Ok(sess)) => {
                                        let mut guard = ipc_state.lock().expect("ipc snapshot mutex");
                                        guard.last_connected_addr = Some(target_addr);
                                        guard.user_disconnected = false;
                                        Some(sess)
                                    }
                                    Ok(Err(err)) => {
                                        let mut guard = ipc_state.lock().expect("ipc snapshot mutex");
                                        guard.pending_pairing = None;
                                        guard.last_error = Some(format!("Connect to {target_addr} failed: {err}"));
                                        guard.connection_status =
                                            "Ready — Connection or pairing rejected".into();
                                        None
                                    }
                                    Err(_) => {
                                        let mut guard = ipc_state.lock().expect("ipc snapshot mutex");
                                        guard.pending_pairing = None;
                                        guard.last_error = Some(format!("Timed out waiting for {target_addr}"));
                                        guard.connection_status =
                                            "Ready — Connection timed out".into();
                                        None
                                    }
                                }
                            }
                        }
                    }
                }
            };

            if shutdown_flag.load(Ordering::Acquire) {
                break;
            }

            if let Some(session) = session_opt {
                run_active_session(
                    session,
                    local_peer_id,
                    &args,
                    config,
                    &overlay_tx,
                    &ipc_state,
                    &store,
                    &shutdown_flag,
                    &shutdown,
                )
                .await;

                if shutdown_flag.load(Ordering::Acquire) {
                    break;
                }

                let mut guard = ipc_state.lock().expect("ipc snapshot mutex");
                guard.pending_pairing = None;
                guard.connection_status =
                    "Ready — Select a discovered PC or accept an incoming request".into();
            }
        }
    }

    let _ = discovery.stop();
}

fn sync_ipc_snapshot(
    ipc_state: &Arc<Mutex<IpcSnapshotState>>,
    coordinator: &SessionCoordinator,
    local_peer_id: PeerId,
    remote_peer_id: PeerId,
    remote_name: &str,
) {
    if let Ok(mut guard) = ipc_state.lock() {
        let _ = local_peer_id;
        guard.connected_peer = Some(remote_peer_id);
        guard.active_peer = coordinator.is_forwarding_active().then_some(remote_peer_id);
        guard.config.clipboard_enabled = coordinator.is_clipboard_enabled();
        guard.config.unified_alt_tab = coordinator.is_unified_alt_tab();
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
        guard.diagnostics = coordinator.diagnostics_snapshot(remote_name);
    }
}

fn spawn_thumbnail_capture(
    ids: Vec<WindowId>,
    local_peer_id: PeerId,
    display_name: String,
    thumb_tx: mpsc::Sender<Vec<(WindowId, Vec<u8>)>>,
) {
    tokio::task::spawn_blocking(move || {
        let mgr = create_platform_window_mgr(local_peer_id, &display_name);
        let mut out = Vec::new();
        for id in ids.into_iter().take(2) {
            if let Ok(Some(bmp)) = mgr.capture_thumbnail(id, 176, 100)
                && let Some(blob) = encode_thumbnail_blob(&bmp)
            {
                out.push((id, blob));
            }
        }
        let _ = thumb_tx.blocking_send(out);
    });
}

fn maybe_apply_preferred_edge(
    coordinator: &mut SessionCoordinator,
    local_peer_id: PeerId,
    remote_peer_id: PeerId,
    preferred_edge: Option<ScreenEdge>,
) -> bool {
    let Some(edge) = preferred_edge else {
        return false;
    };
    if !coordinator.topology().links().is_empty() {
        return true;
    }
    let local_mon = coordinator.topology().peer_monitors(local_peer_id);
    let remote_mon = coordinator.topology().peer_monitors(remote_peer_id);
    if let (Some(src), Some(dst)) = (local_mon.first(), remote_mon.first()) {
        coordinator.set_monitor_link_and_sync(MonitorLink {
            source_peer: local_peer_id,
            source_monitor_id: src.id.clone(),
            source_edge: edge,
            target_peer: remote_peer_id,
            target_monitor_id: dst.id.clone(),
        });
        true
    } else {
        false
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_active_session(
    session: HybridSession,
    local_peer_id: PeerId,
    args: &DaemonArgs,
    config: HybridConfig,
    overlay_tx: &flume::Sender<OverlayIpcEvent>,
    ipc_state: &Arc<Mutex<IpcSnapshotState>>,
    store: &Arc<Mutex<Box<dyn SecretStore>>>,
    shutdown_flag: &Arc<AtomicBool>,
    shutdown: &Arc<Notify>,
) {
    #[cfg(target_os = "windows")]
    let _timer_guard = HighResTimerGuard::new(1);
    #[cfg(target_os = "windows")]
    let _prio_guard = HighPriorityGuard::new();
    #[cfg(target_os = "windows")]
    let _wifi_guard = WifiLowLatencyGuard::new();

    let remote_peer_id = session.peer_id();
    let remote_name = session.peer_name().to_string();
    {
        let mut store_guard = store.lock().expect("secret store mutex");
        let _ = PinnedPeerStore::pin_peer(
            store_guard.as_mut(),
            PinnedPeer {
                peer_id: remote_peer_id,
                display_name: remote_name.clone(),
            },
        );
    }

    let (cmd_tx, mut cmd_rx) = mpsc::channel::<DaemonCommand>(64);
    let (
        initial_clipboard,
        current_unified,
        initial_dpi_scaling,
        initial_sensitivity,
        preferred_edge,
        saved_links,
    ) = {
        let mut guard = ipc_state.lock().expect("ipc snapshot mutex");
        guard.cmd_tx = Some(cmd_tx);
        guard.connected_peer = Some(remote_peer_id);
        guard.connected_peer_name = Some(remote_name.clone());
        guard.pending_pairing = None;
        guard.last_error = None;
        guard.connection_status = format!("Connected to {remote_name}");
        let remote_ip = session.remote_udp_addr().ip();
        let port = guard
            .last_connected_addr
            .filter(|a| a.ip() == remote_ip)
            .map(|a| a.port())
            .unwrap_or(args.listen_port);
        guard.last_connected_addr = Some(SocketAddr::new(remote_ip, port));
        guard.user_disconnected = false;
        (
            guard.config.clipboard_enabled,
            guard.config.unified_alt_tab,
            guard.config.dpi_scaling_enabled,
            guard.config.mouse_sensitivity_pct,
            guard.preferred_edge,
            guard.links.clone(),
        )
    };

    let session = Arc::new(session);
    let mut coordinator = SessionCoordinator::start_full(
        session,
        local_peer_id,
        create_platform_capture(),
        create_platform_emulation(),
        create_platform_window_mgr(local_peer_id, &args.display_name),
        create_platform_clipboard(),
        Some(overlay_tx.clone()),
        config.network_quality,
        args.forward,
        initial_clipboard,
    )
    .expect("start SessionCoordinator");
    coordinator.set_unified_alt_tab(current_unified);
    coordinator.set_mouse_scale(initial_dpi_scaling, initial_sensitivity);

    for link in saved_links {
        coordinator.add_monitor_link(link);
    }

    if let Err(err) = coordinator.sync_local_windows() {
        tracing::warn!(%err, "initial local window sync failed");
    }
    if let Err(err) = coordinator.sync_local_monitors() {
        tracing::warn!(%err, "initial local monitor sync failed");
    }
    sync_ipc_snapshot(
        ipc_state,
        &coordinator,
        local_peer_id,
        remote_peer_id,
        &remote_name,
    );

    #[cfg(target_os = "windows")]
    let watcher_res = kvm_window_mgr::windows::WindowsWindowWatcher::start();
    #[cfg(not(target_os = "windows"))]
    let watcher_res: Result<((), flume::Receiver<kvm_window_mgr::WindowChangeEvent>), ()> = Err(());

    let (_watcher_guard, watcher_rx) = match watcher_res {
        Ok((watcher, rx)) => (Some(watcher), Some(rx)),
        Err(_) => (None, None),
    };

    let (thumb_tx, mut thumb_rx) = mpsc::channel::<Vec<(WindowId, Vec<u8>)>>(4);
    let mut thumb_in_flight = false;
    if current_unified {
        let initial_ids: Vec<WindowId> = coordinator
            .switcher()
            .local_window_ids()
            .into_iter()
            .take(2)
            .collect();
        if !initial_ids.is_empty() {
            thumb_in_flight = true;
            spawn_thumbnail_capture(
                initial_ids,
                local_peer_id,
                args.display_name.clone(),
                thumb_tx.clone(),
            );
        }
    }

    let mut preferred_edge_applied = maybe_apply_preferred_edge(
        &mut coordinator,
        local_peer_id,
        remote_peer_id,
        preferred_edge,
    );
    let mut windows_dirty = false;
    let mut last_window_sync = Instant::now();

    let mut clipboard_tick = tokio::time::interval(Duration::from_millis(250));
    clipboard_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut edge_tick = tokio::time::interval(Duration::from_millis(16));
    edge_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut ipc_sync_tick = tokio::time::interval(Duration::from_millis(250));
    ipc_sync_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut debounce_tick = tokio::time::interval(Duration::from_millis(200));
    debounce_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut thumb_tick = tokio::time::interval(Duration::from_millis(15_000));
    thumb_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        if shutdown_flag.load(Ordering::Acquire) {
            coordinator.close_session();
            break;
        }
        tokio::select! {
            () = shutdown.notified() => {
                tracing::info!("shutdown requested; closing active KVM session");
                coordinator.close_session();
                break;
            }
            step_res = coordinator.step() => {
                match step_res {
                    Ok(Some(reason)) => {
                        tracing::info!(%reason, "session ended cleanly");
                        break;
                    }
                    Ok(None) => {
                        if !preferred_edge_applied {
                            preferred_edge_applied = maybe_apply_preferred_edge(
                                &mut coordinator,
                                local_peer_id,
                                remote_peer_id,
                                preferred_edge,
                            );
                        }
                    }
                    Err(err) => {
                        tracing::error!(%err, "session terminated with error");
                        let mut guard = ipc_state.lock().expect("ipc snapshot mutex");
                        guard.last_error = Some(format!("Session error: {err}"));
                        break;
                    }
                }
            }
            Some(cmd) = cmd_rx.recv() => {
                handle_daemon_command(cmd, &mut coordinator, ipc_state);
                sync_ipc_snapshot(
                    ipc_state,
                    &coordinator,
                    local_peer_id,
                    remote_peer_id,
                    &remote_name,
                );
            }
            Some(captured_thumbs) = thumb_rx.recv() => {
                thumb_in_flight = false;
                coordinator.apply_local_thumbnails(captured_thumbs);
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
                    windows_dirty = true;
                }
            }
            _ = debounce_tick.tick(), if windows_dirty && !coordinator.is_overlay_active() && last_window_sync.elapsed() >= Duration::from_millis(600) => {
                windows_dirty = false;
                last_window_sync = Instant::now();
                let _ = coordinator.sync_local_windows();
            }
            _ = thumb_tick.tick(), if !thumb_in_flight && coordinator.is_unified_alt_tab() && !coordinator.is_overlay_active() && !coordinator.is_forwarding_active() && !coordinator.is_remote_controlling_us() && coordinator.idle_since_input() >= Duration::from_secs(5) => {
                let ids = coordinator
                    .switcher()
                    .select_windows_for_thumbnail_capture(2, Duration::from_secs(60));
                if !ids.is_empty() {
                    thumb_in_flight = true;
                    spawn_thumbnail_capture(
                        ids,
                        local_peer_id,
                        args.display_name.clone(),
                        thumb_tx.clone(),
                    );
                }
            }
            _ = ipc_sync_tick.tick() => {
                sync_ipc_snapshot(
                    ipc_state,
                    &coordinator,
                    local_peer_id,
                    remote_peer_id,
                    &remote_name,
                );
            }
        }
    }

    if let Ok(mut guard) = ipc_state.lock() {
        guard.cmd_tx = None;
        guard.connected_peer = None;
        guard.connected_peer_name = None;
        guard.active_peer = None;
        guard.windows.clear();
        guard.monitors.retain(|m| m.peer_id == local_peer_id);
        guard.diagnostics = DiagnosticsSnapshot::default();
    }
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
        DaemonCommand::SetUnifiedAltTab { enabled, reply } => {
            coordinator.set_unified_alt_tab(enabled);
            let cfg = {
                let mut guard = ipc_state.lock().expect("ipc snapshot mutex");
                guard.config.unified_alt_tab = enabled;
                guard.config.clone()
            };
            let _ = reply.send(cfg);
        }
        DaemonCommand::SetMouseScale {
            dpi_scaling_enabled,
            sensitivity_pct,
            reply,
        } => {
            coordinator.set_mouse_scale(dpi_scaling_enabled, sensitivity_pct);
            let cfg = {
                let mut guard = ipc_state.lock().expect("ipc snapshot mutex");
                guard.config.dpi_scaling_enabled = coordinator.is_dpi_scaling_enabled();
                guard.config.mouse_sensitivity_pct = coordinator.mouse_sensitivity_pct();
                guard.config.clone()
            };
            let _ = reply.send(cfg);
        }
        DaemonCommand::SetMonitorLink { link, reply } => {
            coordinator.set_monitor_link_and_sync(link);
            let _ = reply.send(());
        }
        DaemonCommand::GetIcon { hash, reply } => {
            let _ = reply.send(coordinator.switcher().get_cached_icon(&hash));
        }
        DaemonCommand::ProbeLatency => {
            coordinator.probe_latency();
        }
        DaemonCommand::PanicReclaim => {
            coordinator.panic_reclaim();
        }
        DaemonCommand::Disconnect => {
            coordinator.close_session();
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

    #[test]
    fn detect_local_ipv4_addrs_returns_at_least_one_valid_ip() {
        let ips = detect_local_ipv4_addrs();
        assert!(!ips.is_empty());
        for ip in ips {
            assert!(ip.parse::<Ipv4Addr>().is_ok(), "expected IPv4, got {ip}");
        }
    }

    #[test]
    fn parse_peer_endpoint_adds_default_port_when_omitted() {
        assert_eq!(
            parse_peer_endpoint("192.168.1.50", 24800).unwrap(),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50)), 24800)
        );
        assert_eq!(
            parse_peer_endpoint("192.168.1.50:25000", 24800).unwrap(),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50)), 25000)
        );
        assert!(parse_peer_endpoint("", 24800).is_err());
    }
}
