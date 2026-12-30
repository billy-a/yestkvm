use crate::device_link::DeviceLink;
use crate::file_link::{FileLink, FileLinks};
use crate::held_up::{self, step};
use crate::p2p::session::{LinkEvent, LinkSession};
use crate::p2p::setup::{Link, Radio, Trouble, run_in_time};
use crate::p2p::{
    DirectLinkCapability, WifiRadio, format_p2p_status_summary, probe_local_p2p_capability,
};
use crate::peers::{LastPeer, MAX_PEERS, PeerBook, free_edge, replaces};
use crate::window_moves::{self, in_background};
use crate::{
    ClipboardPayload, ClipboardSyncEngine, MockClipboardProvider, SessionCoordinator,
    UnifiedSwitcherEngine, encode_icon_blob, encode_thumbnail_blob,
};
use kvm_core::{
    DeviceDrivers, DisplayOutputInfo, DpiDeltaScaler, DpiScale, EdgeDetector,
    LockFreeDeltaCoalescer, MonitorLink, MonitorRect, MonitorTopology, NetworkQuality, Options,
    PeerId, PeerProblem, ScreenEdge, StreamInputEvent, StreamSpawnMode, StreamTarget,
    UnifiedWindowAggregator, VddState, WindowId, WindowInfo,
};
use kvm_discovery::{
    DeviceIdentity, DiscoveryEvent, InMemorySecretStore, MdnsPeerDiscovery, NetworkProfileStatus,
    PeerDiscovery, PinnedPeer, PinnedPeerStore, SecretStore, current_network_profile,
};
use kvm_input_capture::hub::InputHub;
use kvm_input_capture::mock::MockInputCapture;
use kvm_input_capture::{CaptureConfig, CapturedInputEvent, InputCapture};
use kvm_input_emulation::mock::MockInputEmulation;
use kvm_input_emulation::{EmulatedInputEvent, InputEmulation};
use kvm_ipc::{
    ActiveStreamIpcItem, ConnectedPeer, DEFAULT_IPC_ENDPOINT, DaemonConfigSummary,
    DiagnosticsSnapshot, DiscoveredPeerItem, IpcClient, IpcRequest, IpcResponse, IpcServer,
    LocalDevices, LocalMicrophone, OverlayIpcEvent, PeerMonitorItem, PeerSummary,
    PendingPairingInfo, SetupStateSnapshot, Sharing,
};
use kvm_proto::{
    ControlMessage, Decision, FocusOutcome, HybridConfig, HybridListener, HybridSession, IconCache,
    LinkStep, PeerAuthPolicy, StaticKeypair, TransportError, TransportSession, VideoStreamBroker,
};
use kvm_stream::{
    StreamCapabilities, StreamQualityPreset, ViewerRequest, ViewingScreen,
    WindowStreamReceiverHandle, WindowStreamSenderHandle, align_and_clamp_dimensions,
    derive_stream_auth_token, detach_virtual_display, encode_video_preamble,
    extend_virtual_display, generate_stream_key, probe_display_outputs,
    probe_local_stream_capabilities, vdd_state, watch_display_changes,
};
use kvm_window_mgr::mock::MockWindowManager;
use kvm_window_mgr::{FocusResult, WindowManager};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::{Notify, Semaphore, broadcast, mpsc, oneshot};

const VERSION: &str = env!("CARGO_PKG_VERSION");

const fn default_true() -> bool {
    true
}

const fn default_sensitivity_pct() -> u16 {
    100
}

fn default_stream_preset() -> String {
    "balanced".into()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PersistedPrefs {
    #[serde(default)]
    unified_alt_tab: bool,
    #[serde(default = "default_true")]
    clipboard_enabled: bool,
    #[serde(default)]
    preferred_edge: Option<ScreenEdge>,
    #[serde(default)]
    dpi_scaling_enabled: bool,
    #[serde(default = "default_sensitivity_pct")]
    mouse_sensitivity_pct: u16,
    #[serde(default)]
    window_streaming_enabled: bool,
    #[serde(default = "default_true")]
    drag_to_stream_enabled: bool,
    #[serde(default = "default_stream_preset")]
    stream_quality_preset: String,
    #[serde(default)]
    options: Options,
    /// Up to 0.1.0-beta.17 there was only one PC, at `preferred_edge`.
    #[serde(default, skip_serializing)]
    last_peer: Option<LastPeer>,
    #[serde(default)]
    peers: PeerBook,
}

impl Default for PersistedPrefs {
    fn default() -> Self {
        Self {
            unified_alt_tab: false,
            clipboard_enabled: true,
            preferred_edge: None,
            dpi_scaling_enabled: false,
            mouse_sensitivity_pct: 100,
            window_streaming_enabled: false,
            drag_to_stream_enabled: true,
            stream_quality_preset: default_stream_preset(),
            options: Options::default(),
            last_peer: None,
            peers: PeerBook::default(),
        }
    }
}

pub(crate) fn prefs_file_path() -> Option<PathBuf> {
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
    parse_prefs(&raw)
}

fn parse_prefs(raw: &str) -> PersistedPrefs {
    let mut prefs: PersistedPrefs = serde_json::from_str(raw).unwrap_or_default();
    if let Some(last) = prefs.last_peer.take() {
        prefs.peers.remember(last.peer_id, last.addr);
        if let Some(edge) = prefs.preferred_edge {
            prefs.peers.set_edge(last.peer_id, edge);
        }
    }
    prefs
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

/// Settings of Windows for low delay. They count for the whole process, so all sessions hold the
/// same ones.
struct SessionBoost {
    #[cfg(target_os = "windows")]
    _guards: (HighResTimerGuard, PowerThrottlingGuard, HighPriorityGuard),
}

impl SessionBoost {
    fn shared() -> Arc<Self> {
        static CURRENT: Mutex<std::sync::Weak<SessionBoost>> = Mutex::new(std::sync::Weak::new());
        let mut current = CURRENT.lock().expect("session boost poisoned");
        current.upgrade().unwrap_or_else(|| {
            let boost = Arc::new(Self {
                #[cfg(target_os = "windows")]
                _guards: (
                    HighResTimerGuard::new(1),
                    PowerThrottlingGuard::new(),
                    HighPriorityGuard::new(),
                ),
            });
            *current = Arc::downgrade(&boost);
            boost
        })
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
struct PowerThrottlingGuard(bool);

#[cfg(target_os = "windows")]
impl PowerThrottlingGuard {
    fn new() -> Self {
        use std::ffi::c_void;
        use windows::Win32::System::Threading::{
            GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE,
            ProcessPowerThrottling, SetProcessInformation,
        };
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED
                | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            StateMask: 0,
        };
        // SAFETY: Opts windowless daemon out of Windows 11 EcoQoS Efficiency Mode and timer
        // resolution throttling during active KVM sessions.
        let ok = unsafe {
            SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                (&raw const state).cast::<c_void>(),
                std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            )
        }
        .is_ok();
        Self(ok)
    }
}

#[cfg(target_os = "windows")]
impl Drop for PowerThrottlingGuard {
    fn drop(&mut self) {
        if !self.0 {
            return;
        }
        use std::ffi::c_void;
        use windows::Win32::System::Threading::{
            GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, SetProcessInformation,
        };
        let reset = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: 0,
            StateMask: 0,
        };
        // SAFETY: Restores default Windows process power management when session disconnects.
        unsafe {
            let _ = SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                (&raw const reset).cast::<c_void>(),
                std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            );
        }
    }
}

#[cfg(target_os = "windows")]
struct WifiLowLatencyGuard {
    handle: windows::Win32::Foundation::HANDLE,
    streaming_guids: Vec<windows::core::GUID>,
    bg_scan_guids: Vec<windows::core::GUID>,
}

#[cfg(target_os = "windows")]
impl WifiLowLatencyGuard {
    fn new() -> Self {
        use std::ffi::c_void;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::NetworkManagement::WiFi::{
            WLAN_INTERFACE_INFO_LIST, WlanCloseHandle, WlanEnumInterfaces, WlanFreeMemory,
            WlanOpenHandle, WlanSetInterface, wlan_intf_opcode_background_scan_enabled,
            wlan_intf_opcode_media_streaming_mode,
        };

        let mut handle = HANDLE::default();
        let mut negotiated: u32 = 0;
        // SAFETY: Opens a temporary WLAN client handle to enable Windows Media Streaming Mode.
        let open_res = unsafe { WlanOpenHandle(2, None, &raw mut negotiated, &raw mut handle) };
        if open_res != 0 || handle.is_invalid() {
            return Self {
                handle: HANDLE::default(),
                streaming_guids: Vec::new(),
                bg_scan_guids: Vec::new(),
            };
        }

        let mut list_ptr: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
        // SAFETY: `handle` is open; `list_ptr` is freed via `WlanFreeMemory` below.
        let enum_res = unsafe { WlanEnumInterfaces(handle, None, &raw mut list_ptr) };
        let mut streaming_guids = Vec::new();
        let mut bg_scan_guids = Vec::new();
        if enum_res == 0 && !list_ptr.is_null() {
            // SAFETY: `list_ptr` points to a valid `WLAN_INTERFACE_INFO_LIST` with `dwNumberOfItems` entries.
            let infos = unsafe {
                let count = (*list_ptr).dwNumberOfItems as usize;
                std::slice::from_raw_parts((*list_ptr).InterfaceInfo.as_ptr(), count)
            };
            let enable: u32 = 1;
            let disable: u32 = 0;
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
                    streaming_guids.push(guid);
                }
                // Best-effort disable background SSID scanning during active session to eliminate
                // periodic 100 ms radio off-channel stalls while keeping current connection intact.
                let bg_res = unsafe {
                    WlanSetInterface(
                        handle,
                        &raw const guid,
                        wlan_intf_opcode_background_scan_enabled,
                        std::mem::size_of::<u32>() as u32,
                        (&raw const disable).cast::<c_void>(),
                        None,
                    )
                };
                if bg_res == 0 {
                    bg_scan_guids.push(guid);
                }
            }
            // SAFETY: `list_ptr` was allocated by `WlanEnumInterfaces`.
            unsafe {
                WlanFreeMemory(list_ptr.cast());
            }
        }

        if streaming_guids.is_empty() && bg_scan_guids.is_empty() {
            // SAFETY: Nothing enabled; close the WLAN handle immediately.
            unsafe {
                let _ = WlanCloseHandle(handle, None);
            }
            return Self {
                handle: HANDLE::default(),
                streaming_guids,
                bg_scan_guids,
            };
        }

        tracing::info!(
            streaming_interfaces = streaming_guids.len(),
            bg_scan_suppressed = bg_scan_guids.len(),
            "enabled Windows WLAN Media Streaming Mode & background scan suppression"
        );
        Self {
            handle,
            streaming_guids,
            bg_scan_guids,
        }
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
            WlanCloseHandle, WlanSetInterface, wlan_intf_opcode_background_scan_enabled,
            wlan_intf_opcode_media_streaming_mode,
        };
        let disable: u32 = 0;
        let enable: u32 = 1;
        for guid in &self.streaming_guids {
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
        for guid in &self.bg_scan_guids {
            // SAFETY: Re-enables background scanning only on interfaces where we disabled it.
            unsafe {
                let _ = WlanSetInterface(
                    self.handle,
                    guid,
                    wlan_intf_opcode_background_scan_enabled,
                    std::mem::size_of::<u32>() as u32,
                    (&raw const enable).cast::<c_void>(),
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

    crate::log_file::start_logging("yestkvm");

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
/// What this PC can share, and which drivers it has. Takes a few milliseconds.
fn find_local_devices() -> LocalDevices {
    LocalDevices {
        microphone: match kvm_audio::default_microphone() {
            None => LocalMicrophone::Missing,
            Some((name, false)) => LocalMicrophone::Found(name),
            Some((name, true)) => LocalMicrophone::OnlyVirtual(name),
        },
        gamepads: kvm_gamepad::plugged_in(),
        drivers: DeviceDrivers {
            microphone: kvm_audio::virtual_microphone().is_some(),
            gamepad: kvm_gamepad::driver_ready(),
        },
    }
}

async fn update_local_devices(state: &SharedState) {
    if let Ok(found) = tokio::task::spawn_blocking(find_local_devices).await {
        let mut guard = state.lock().expect("ipc snapshot mutex");
        guard.local_devices = found;
        guard.local_devices_known = true;
    }
}

/// The addresses change with the network, and the user can make a public network private.
async fn update_network(state: &SharedState) {
    let found =
        tokio::task::spawn_blocking(|| (detect_local_ipv4_addrs(), current_network_profile()));
    if let Ok((addresses, profile)) = found.await {
        let mut guard = state.lock().expect("ipc snapshot mutex");
        guard.local_addresses = addresses;
        guard.config.network_profile = format!("{profile:?}");
    }
}

/// Why `new` can't be used. Something that is on already stays on, it starts to work when the
/// other PC is ready.
fn options_refusal(state: &IpcSnapshotState, new: &Options) -> Option<String> {
    let now = state.config.options;
    if new.switch_hotkey.is_some() && new.switch_hotkey == new.lock_hotkey {
        return Some("Both shortcuts use the same keys.".into());
    }
    let (local, peers) = (&state.local_devices, state.connected_peers());
    let refusal = |on: bool, was_on: bool, what: &str, sharing: Sharing| {
        let problem = sharing.problem().filter(|_| on && !was_on)?;
        Some(format!("The {what} can't be shared yet. {problem}"))
    };
    refusal(
        new.send_microphone,
        now.send_microphone,
        "microphone",
        Sharing::of_microphone(local, &peers),
    )
    .or_else(|| {
        refusal(
            new.send_gamepad,
            now.send_gamepad,
            "gamepads",
            Sharing::of_gamepads(local, &peers),
        )
    })
}

fn parse_peer_endpoint(raw: &str, default_port: u16) -> Result<SocketAddr, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("endpoint cannot be empty".into());
    }
    let given = (trimmed.parse::<SocketAddr>().ok())
        .or_else(|| Some(SocketAddr::new(trimmed.parse().ok()?, default_port)));
    if let Some(addr) = given {
        return if addr.is_ipv4() {
            Ok(addr)
        } else {
            Err("Yest KVM needs the IPv4 address of the other PC, for example 192.168.1.50.".into())
        };
    }
    if let Ok(mut resolved) = (trimmed, default_port).to_socket_addrs()
        && let Some(first) = resolved.find(SocketAddr::is_ipv4)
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
    #[cfg(all(target_os = "windows", not(test)))]
    {
        Box::new(kvm_input_capture::windows::WindowsInputCapture::new())
    }
    #[cfg(any(not(target_os = "windows"), test))]
    {
        Box::new(MockInputCapture::new())
    }
}

fn create_platform_emulation() -> Box<dyn InputEmulation> {
    #[cfg(all(target_os = "windows", not(test)))]
    {
        use kvm_input_emulation::queued::{MouseJobs, QueuedEmulation};
        use kvm_input_emulation::windows::WindowsInputEmulation;
        static MOUSE_JOBS: OnceLock<MouseJobs> = OnceLock::new();
        Box::new(QueuedEmulation::new(
            Box::new(WindowsInputEmulation::new()),
            Box::new(WindowsInputEmulation::new()),
            MOUSE_JOBS.get_or_init(MouseJobs::default).clone(),
        ))
    }
    #[cfg(any(not(target_os = "windows"), test))]
    {
        Box::new(MockInputEmulation::new())
    }
}

fn create_platform_window_mgr(local_peer_id: PeerId, name: &str) -> Box<dyn WindowManager> {
    #[cfg(all(target_os = "windows", not(test)))]
    {
        Box::new(kvm_window_mgr::windows::WindowsWindowManager::new(
            local_peer_id,
            name,
        ))
    }
    #[cfg(any(not(target_os = "windows"), test))]
    {
        let _ = (local_peer_id, name);
        Box::new(MockWindowManager::default())
    }
}

fn create_platform_clipboard(link: Arc<FileLink>) -> Box<dyn crate::ClipboardProvider> {
    #[cfg(all(target_os = "windows", not(test)))]
    {
        Box::new(crate::WindowsClipboardProvider::with_file_paste(link))
    }
    #[cfg(any(not(target_os = "windows"), test))]
    {
        let _ = link;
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
    SetCursorLocked {
        locked: bool,
        reply: oneshot::Sender<DaemonConfigSummary>,
    },
    SetOptions {
        options: Options,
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
    HoldDrivers {
        hold: bool,
        reply: oneshot::Sender<()>,
    },
    Disconnect,
    ResyncP2pCapability,
    SetDirectP2p {
        enabled: bool,
    },
    SetWindowStreaming {
        enabled: bool,
        drag_to_stream: bool,
        quality_preset: String,
        reply: oneshot::Sender<DaemonConfigSummary>,
    },
    StartWindowStream {
        window_id: WindowId,
        reply: oneshot::Sender<Result<u64, String>>,
    },
    OpenPeerWindow {
        window_id: WindowId,
        reply: oneshot::Sender<Result<(), String>>,
    },
    StartDisplayStream {
        monitor_id: String,
        reply: oneshot::Sender<Result<u64, String>>,
    },
    StopWindowStream {
        stream_id: Option<u64>,
        reply: oneshot::Sender<usize>,
    },
    /// The monitors of this PC changed. They come along because asking for them waits while Windows
    /// is changing them.
    ResyncMonitors {
        monitors: Vec<MonitorRect>,
        outputs: Vec<DisplayOutputInfo>,
    },
    /// Closes every app shown from the virtual monitor and returns the number brought back.
    ReturnParkedWindows {
        reply: oneshot::Sender<usize>,
    },
}

enum StandbyCommand {
    Connect(SocketAddr),
}

enum SessionExitReason {
    Disconnected,
    SwitchToDirectP2p(Link),
    SwitchToLan {
        lan_addr: SocketAddr,
        is_client: bool,
    },
}

#[derive(Clone)]
struct PendingPairingState {
    /// Tells apart the connection attempts.
    attempt: u64,
    info: PendingPairingInfo,
    /// `None` once the user has answered.
    answer: Option<flume::Sender<bool>>,
}

type CachedRgba = (u32, u32, Vec<u8>);
type SharedState = Arc<Mutex<IpcSnapshotState>>;
type ImageCacheMap = Arc<Mutex<HashMap<[u8; 32], CachedRgba>>>;

/// What the settings window and the command line see. The main session writes to the one the app
/// starts with. Every other session has its own, listed in `others`.
#[derive(Clone)]
struct IpcSnapshotState {
    /// Locked after the main one, never the other way round.
    others: Vec<SharedState>,
    /// Keeps the main place for a PC that is expected back.
    main_kept_for: Option<(PeerId, Instant)>,
    peers: PeerBook,
    /// When this PC was put at its edge.
    placed_at: Option<Instant>,
    /// Only kept up to date in the main one.
    local_devices: LocalDevices,
    local_devices_known: bool,
    peer_drivers: Option<DeviceDrivers>,
    peer_problem: Option<PeerProblem>,
    local_peer_id: PeerId,
    local_addresses: Vec<String>,
    connection_status: String,
    connected_peer: Option<PeerId>,
    connected_peer_name: Option<String>,
    active_peer: Option<PeerId>,
    windows: Vec<WindowInfo>,
    streamed_windows: Vec<(WindowId, String)>,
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
    saved_lan_addr: Option<SocketAddr>,
    p2p_local_cap: DirectLinkCapability,
    p2p_remote_cap: Option<DirectLinkCapability>,
    p2p_connecting: bool,
    /// What is being tried while it connects.
    p2p_progress: String,
    p2p_status_text: String,
    stream_cap: StreamCapabilities,
    active_streams: Vec<ActiveStreamIpcItem>,
    vdd_state: VddState,
    display_outputs: Vec<DisplayOutputInfo>,
    virtual_monitor_starting: bool,
    /// Peer whose extended display should come back after an unexpected drop.
    resume_extend_peer: Option<PeerId>,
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
        p2p_local_cap: DirectLinkCapability,
        stream_cap: StreamCapabilities,
    ) -> Self {
        let display_outputs = probe_display_outputs();
        let vdd_state = vdd_state();
        let p2p_status_text =
            format_p2p_status_summary(false, &p2p_local_cap, None, config.p2p_active, None, None);
        Self {
            others: Vec::new(),
            main_kept_for: None,
            peers: PeerBook::default(),
            placed_at: None,
            local_devices: LocalDevices::default(),
            local_devices_known: false,
            peer_drivers: None,
            peer_problem: None,
            local_peer_id,
            local_addresses,
            connection_status: "Starting up...".into(),
            connected_peer: None,
            connected_peer_name: None,
            active_peer: None,
            windows: Vec::new(),
            streamed_windows: Vec::new(),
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
            saved_lan_addr: None,
            p2p_local_cap,
            p2p_remote_cap: None,
            p2p_connecting: false,
            p2p_progress: String::new(),
            p2p_status_text,
            stream_cap,
            active_streams: Vec::new(),
            vdd_state,
            display_outputs,
            virtual_monitor_starting: false,
            resume_extend_peer: None,
            cmd_tx: None,
            standby_tx: None,
        }
    }

    /// The state for one more session next to the main one.
    fn for_another_peer(&self) -> Self {
        let mut own = self.clone();
        own.others.clear();
        own.connected_peer = None;
        own.connected_peer_name = None;
        own.active_peer = None;
        own.windows.clear();
        own.streamed_windows.clear();
        own.active_streams.clear();
        own.monitors.clear();
        own.links.clear();
        own.placed_at = None;
        own.peer_drivers = None;
        own.peer_problem = None;
        own.last_error = None;
        own.pending_pairing = None;
        own.saved_lan_addr = None;
        own.resume_extend_peer = None;
        own.p2p_remote_cap = None;
        own.p2p_connecting = false;
        own.p2p_local_cap = DirectLinkCapability {
            supported: false,
            reason: "it already has a Wi-Fi Direct link or stream with another PC".into(),
            ..self.p2p_local_cap.clone()
        };
        own.config.p2p_active = false;
        own.config.p2p_enabled = false;
        own.cmd_tx = None;
        own
    }

    /// Takes the session with `peer` off the list. Does nothing unless it crashed.
    fn clear_session(&mut self, peer: PeerId) {
        self.others.retain(|other| {
            other
                .lock()
                .is_ok_and(|other| other.connected_peer != Some(peer))
        });
        if self.connected_peer == Some(peer) {
            tracing::error!(peer = %peer.short_hex(), "the session ended without cleaning up");
            self.connected_peer = None;
            self.connected_peer_name = None;
            self.active_peer = None;
            self.cmd_tx = None;
            self.active_streams.clear();
            self.connection_status = READY.into();
            self.end_p2p();
        }
    }

    /// Takes the main place for `peer` when it is free.
    fn claim_main(&mut self, peer: PeerId) -> bool {
        let kept_for_another = self
            .main_kept_for
            .is_some_and(|(kept, until)| kept != peer && Instant::now() < until);
        if self.connected_peer.is_some() || kept_for_another {
            return false;
        }
        self.connected_peer = Some(peer);
        self.main_kept_for = None;
        true
    }

    fn is_connected_to(&self, peer: PeerId) -> bool {
        self.connected_peers().iter().any(|p| p.peer_id == peer)
    }

    /// The main one first.
    fn connected_peers(&self) -> Vec<ConnectedPeer> {
        let mut peers: Vec<ConnectedPeer> = self.own_peer().into_iter().collect();
        for other in &self.others {
            let other = other.lock().expect("ipc snapshot mutex");
            peers.extend(other.own_peer().map(|peer| ConnectedPeer {
                main: false,
                ..peer
            }));
        }
        peers
    }

    fn own_peer(&self) -> Option<ConnectedPeer> {
        let peer_id = self.connected_peer?;
        Some(ConnectedPeer {
            peer_id,
            display_name: self
                .connected_peer_name
                .clone()
                .unwrap_or_else(|| format!("peer-{}", peer_id.short_hex())),
            edge: self.edge_of(peer_id).map(|(_, edge)| edge),
            main: true,
            controlled: self.active_peer.is_some(),
            drivers: self.peer_drivers,
            problem: self.peer_problem,
        })
    }

    /// Monitor and edge of this PC where `peer` is.
    fn edge_of(&self, peer: PeerId) -> Option<(String, ScreenEdge)> {
        self.links
            .iter()
            .find(|l| l.source_peer == self.local_peer_id && l.target_peer == peer)
            .map(|l| (l.source_monitor_id.clone(), l.source_edge))
    }

    /// The edge `peer` was at before. A PC that is new gets the edge picked last, unless another
    /// PC is there.
    fn edge_for_new_session(&self, peer: PeerId) -> Option<ScreenEdge> {
        let free = |edge: &ScreenEdge| {
            let others = self.connected_peers();
            !others
                .iter()
                .any(|p| p.peer_id != peer && p.edge == Some(*edge))
        };
        self.peers
            .edge(peer)
            .or_else(|| self.preferred_edge.filter(free))
    }

    /// Commands to every session, the main one first.
    fn all_sessions(&self) -> Vec<mpsc::Sender<DaemonCommand>> {
        let others = self.others.iter().filter_map(|other| {
            let other = other.lock().expect("ipc snapshot mutex");
            other.cmd_tx.clone()
        });
        self.cmd_tx.clone().into_iter().chain(others).collect()
    }

    fn session_with(&self, peer: PeerId) -> Option<mpsc::Sender<DaemonCommand>> {
        if self.connected_peer == Some(peer) {
            return self.cmd_tx.clone();
        }
        self.others.iter().find_map(|other| {
            let other = other.lock().expect("ipc snapshot mutex");
            (other.connected_peer == Some(peer))
                .then(|| other.cmd_tx.clone())
                .flatten()
        })
    }

    fn start_p2p(&mut self) {
        self.config.p2p_enabled = true;
        self.p2p_connecting = true;
        self.p2p_progress.clear();
        self.last_error = None;
        self.refresh_p2p_status();
    }

    fn end_p2p(&mut self) {
        self.config.p2p_active = false;
        self.config.p2p_enabled = false;
        self.p2p_connecting = false;
        self.p2p_progress.clear();
        self.refresh_p2p_status();
    }

    fn refresh_p2p_status(&mut self) {
        let active_ep = self
            .config
            .p2p_active
            .then_some(self.diagnostics.remote_endpoint.as_str());
        self.p2p_status_text = format_p2p_status_summary(
            self.connected_peer.is_some(),
            &self.p2p_local_cap,
            self.p2p_remote_cap.as_ref(),
            self.config.p2p_active,
            self.p2p_connecting.then_some(self.p2p_progress.as_str()),
            active_ep,
        );
    }
}

fn persist_state_prefs(state_ref: &SharedState) {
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
                window_streaming_enabled: guard.config.window_streaming_enabled,
                drag_to_stream_enabled: guard.config.drag_to_stream_enabled,
                stream_quality_preset: guard.config.stream_quality_preset.clone(),
                options: guard.config.options,
                last_peer: None,
                peers: guard.peers.clone(),
            },
        )
    };
    save_persisted_prefs(ephemeral, &prefs);
}

fn collect_peer_summaries(state: &IpcSnapshotState, store: &dyn SecretStore) -> Vec<PeerSummary> {
    let connected = state.connected_peers();
    let pinned = PinnedPeerStore::load_all(store).unwrap_or_default();
    let can_wake = |peer| {
        let adapters = state.peers.wake_adapters(peer);
        (!adapters.is_empty()).then(|| adapters.iter().any(|a| a.ready))
    };
    let mut peers: Vec<PeerSummary> = connected
        .iter()
        .map(|p| PeerSummary {
            peer_id: p.peer_id,
            display_name: p.display_name.clone(),
            connected: true,
            can_wake: can_wake(p.peer_id),
        })
        .collect();
    peers.extend(
        pinned
            .into_iter()
            .filter(|p| !connected.iter().any(|c| c.peer_id == p.peer_id))
            .map(|p| PeerSummary {
                can_wake: can_wake(p.peer_id),
                peer_id: p.peer_id,
                display_name: p.display_name,
                connected: false,
            }),
    );
    peers
}

/// Asks a paired PC to wake up. Returns what to tell the user.
async fn wake_peer(state: &SharedState, peer: PeerId) -> Result<String, String> {
    let (adapters, own) = {
        let guard = state.lock().expect("ipc snapshot mutex");
        let own: Vec<Ipv4Addr> = guard
            .local_addresses
            .iter()
            .filter_map(|address| address.parse().ok())
            .collect();
        (guard.peers.wake_adapters(peer).to_vec(), own)
    };
    if adapters.is_empty() {
        return Err("Connect to that PC once with this version first.".into());
    }
    // A sleeping adapter can miss one.
    for _ in 0..3 {
        kvm_discovery::wake::wake(&adapters, &own)
            .map_err(|err| format!("Could not send the wake signal: {err}"))?;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(if adapters.iter().any(|a| a.ready) {
        "Wake signal sent. The PC may need a minute.".into()
    } else {
        "Wake signal sent, but that PC was last seen without a network adapter that may wake it. \
         It needs a cable, and \"Allow this device to wake the computer\" in Device Manager."
            .into()
    })
}

/// Sends a change of the settings to every session, and returns the settings after it.
async fn tell_sessions(
    state: &SharedState,
    command: impl Fn(oneshot::Sender<DaemonConfigSummary>) -> DaemonCommand,
) -> DaemonConfigSummary {
    let sessions = state.lock().expect("ipc snapshot mutex").all_sessions();
    for session in sessions {
        let (reply, done) = oneshot::channel();
        if session.send(command(reply)).await.is_ok() {
            let _ = done.await;
        }
    }
    state.lock().expect("ipc snapshot mutex").config.clone()
}

fn build_setup_state(state: &IpcSnapshotState, store: &dyn SecretStore) -> SetupStateSnapshot {
    let paired_peers = collect_peer_summaries(state, store);
    let connected_peers = state.connected_peers();
    let connected_peer = connected_peers.first();
    let connected_peer = connected_peer
        .and_then(|c| paired_peers.iter().find(|p| p.peer_id == c.peer_id))
        .cloned();
    let connection_status = match connected_peers.as_slice() {
        [] => state.connection_status.clone(),
        [only] if state.config.p2p_active => {
            format!("Connected to {} (Direct P2P)", only.display_name)
        }
        several => {
            let names: Vec<&str> = several.iter().map(|p| p.display_name.as_str()).collect();
            format!("Connected to {}", names.join(", "))
        }
    };
    let mut diagnostics = state.diagnostics.clone();
    if let Some(peer) = connected_peers.iter().find(|p| p.controlled) {
        diagnostics.input_state = format!("Controlling {}", peer.display_name);
    }
    let mut monitors = state.monitors.clone();
    let mut links = state.links.clone();
    let mut last_error = state.last_error.clone();
    for other in &state.others {
        let other = other.lock().expect("ipc snapshot mutex");
        let theirs = |m: &&PeerMonitorItem| m.peer_id != state.local_peer_id;
        monitors.extend(other.monitors.iter().filter(theirs).cloned());
        links.extend(other.links.iter().cloned());
        last_error = last_error.or_else(|| other.last_error.clone());
    }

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
        cursor_locked: state.config.cursor_locked,
        connection_status,
        connected_peer,
        connected_peers,
        local_devices: state.local_devices.clone(),
        pending_pairing: state.pending_pairing.as_ref().map(|p| p.info.clone()),
        discovered_peers: state.discovered_peers.clone(),
        paired_peers,
        monitors,
        links,
        last_error,
        diagnostics,
        p2p_local_supported: state.p2p_local_cap.supported,
        p2p_remote_supported: state.p2p_remote_cap.as_ref().is_some_and(|c| c.supported),
        p2p_enabled: state.config.p2p_enabled,
        p2p_active: state.config.p2p_active,
        p2p_connecting: state.p2p_connecting,
        p2p_status_text: state.p2p_status_text.clone(),
        window_streaming_enabled: state.config.window_streaming_enabled,
        drag_to_stream_enabled: state.config.drag_to_stream_enabled,
        stream_quality_preset: state.config.stream_quality_preset.clone(),
        stream_capability_text: state.stream_cap.summary.clone(),
        stream_hw_encoder: state.stream_cap.hw_encoder,
        active_streams: state.active_streams.clone(),
        vdd_installed: state.vdd_state.is_installed(),
        vdd_status_text: state.vdd_state.summary().to_string(),
        vdd_state: state.vdd_state,
        display_outputs: state.display_outputs.clone(),
        options: state.config.options,
    }
}

/// Another copy of Yest KVM can still have the endpoint: one that was just closed first puts its
/// windows back. Without it the window and Alt+Tab would get nothing, so wait for it.
async fn bind_ipc_server(endpoint: &str) -> IpcServer {
    let mut told = false;
    loop {
        match IpcServer::bind(endpoint) {
            Ok(server) => return server,
            Err(err) if !told => {
                tracing::warn!(%err, endpoint, "local IPC endpoint is taken, waiting for it");
                told = true;
            }
            Err(_) => {}
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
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
        let mut server = bind_ipc_server(DEFAULT_IPC_ENDPOINT).await;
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
                                        let peers = guard.connected_peers();
                                        IpcResponse::Status {
                                            active_peer: peers
                                                .iter()
                                                .find(|p| p.controlled)
                                                .map(|p| p.peer_id),
                                            peer_count: peers.len(),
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
                                    let sessions = state_ref
                                        .lock()
                                        .expect("ipc snapshot mutex")
                                        .all_sessions();
                                    let resp = if sessions.is_empty() {
                                        IpcResponse::Error(
                                            "Connect to a PC first to test latency.".into(),
                                        )
                                    } else {
                                        IpcResponse::Ok {
                                            message: "Sent ping to peer.".into(),
                                        }
                                    };
                                    for tx in sessions {
                                        let _ = tx.send(DaemonCommand::ProbeLatency).await;
                                    }
                                    let _ = conn.send(&resp).await;
                                }
                                Ok(IpcRequest::PanicReclaim) => {
                                    let sessions = state_ref
                                        .lock()
                                        .expect("ipc snapshot mutex")
                                        .all_sessions();
                                    for tx in sessions {
                                        let _ = tx.send(DaemonCommand::PanicReclaim).await;
                                    }
                                    let _ = conn
                                        .send(&IpcResponse::Ok {
                                            message: "Control returned to this PC.".into(),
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
                                    let (default_port, standby_tx) = {
                                        let mut guard =
                                            state_ref.lock().expect("ipc snapshot mutex");
                                        guard.last_error = None;
                                        (guard.config.listen_port, guard.standby_tx.clone())
                                    };
                                    let resp = match parse_peer_endpoint(&endpoint, default_port) {
                                        Ok(addr) => {
                                            let refused = connect_refusal(
                                                &state_ref.lock().expect("ipc snapshot mutex"),
                                                addr,
                                            );
                                            if let Some(refused) = refused {
                                                IpcResponse::Error(refused)
                                            } else if let Some(tx) = standby_tx
                                                && tx
                                                    .send(StandbyCommand::Connect(addr))
                                                    .await
                                                    .is_ok()
                                            {
                                                let message = format!("Connecting to {addr}...");
                                                state_ref
                                                    .lock()
                                                    .expect("ipc snapshot mutex")
                                                    .connection_status = message.clone();
                                                IpcResponse::Ok { message }
                                            } else {
                                                IpcResponse::Error(
                                                    "This copy was started for one connection only."
                                                        .into(),
                                                )
                                            }
                                        }
                                        Err(msg) => IpcResponse::Error(msg),
                                    };
                                    let _ = conn.send(&resp).await;
                                }
                                Ok(IpcRequest::DisconnectPeer { peer_id }) => {
                                    let sessions = {
                                        let mut guard =
                                            state_ref.lock().expect("ipc snapshot mutex");
                                        if let Some(peer) = peer_id {
                                            guard.peers.forget(peer);
                                            guard.session_with(peer).into_iter().collect()
                                        } else {
                                            guard.peers.known.clear();
                                            guard.all_sessions()
                                        }
                                    };
                                    persist_state_prefs(&state_ref);
                                    let message = if sessions.is_empty() {
                                        "No active peer connection."
                                    } else {
                                        "Disconnecting..."
                                    };
                                    for tx in sessions {
                                        let _ = tx.send(DaemonCommand::Disconnect).await;
                                    }
                                    let _ = conn
                                        .send(&IpcResponse::Ok {
                                            message: message.into(),
                                        })
                                        .await;
                                }
                                Ok(IpcRequest::RespondPairing { peer_id, approve }) => {
                                    let (decision_tx, matched) = {
                                        let mut guard =
                                            state_ref.lock().expect("ipc snapshot mutex");
                                        if let Some(pending) = guard.pending_pairing.as_mut()
                                            && pending.info.peer_id == peer_id
                                        {
                                            let tx = pending.answer.take();
                                            pending.info.confirmed = approve;
                                            if approve {
                                                guard.connection_status =
                                                    "Waiting for the other PC to confirm the code..."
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
                                    {
                                        let mut guard =
                                            state_ref.lock().expect("ipc snapshot mutex");
                                        guard.config.clipboard_enabled = enabled;
                                    }
                                    persist_state_prefs(&state_ref);
                                    let cfg = tell_sessions(&state_ref, |reply| {
                                        DaemonCommand::SetClipboardEnabled { enabled, reply }
                                    })
                                    .await;
                                    let _ = conn.send(&IpcResponse::Config(cfg)).await;
                                }
                                Ok(IpcRequest::SetOptions(options)) => {
                                    let refused = options_refusal(
                                        &state_ref.lock().expect("ipc snapshot mutex"),
                                        &options,
                                    );
                                    if let Some(refused) = refused {
                                        let _ = conn.send(&IpcResponse::Error(refused)).await;
                                        continue;
                                    }
                                    {
                                        let mut guard =
                                            state_ref.lock().expect("ipc snapshot mutex");
                                        guard.config.options = options;
                                    }
                                    persist_state_prefs(&state_ref);
                                    let cfg = tell_sessions(&state_ref, |reply| {
                                        DaemonCommand::SetOptions { options, reply }
                                    })
                                    .await;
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
                                    let sensitivity_pct = sensitivity_pct.clamp(25, 400);
                                    {
                                        let mut guard =
                                            state_ref.lock().expect("ipc snapshot mutex");
                                        guard.config.dpi_scaling_enabled = dpi_scaling_enabled;
                                        guard.config.mouse_sensitivity_pct = sensitivity_pct;
                                    }
                                    persist_state_prefs(&state_ref);
                                    let cfg = tell_sessions(&state_ref, |reply| {
                                        DaemonCommand::SetMouseScale {
                                            dpi_scaling_enabled,
                                            sensitivity_pct,
                                            reply,
                                        }
                                    })
                                    .await;
                                    let _ = conn.send(&IpcResponse::Config(cfg)).await;
                                }
                                Ok(IpcRequest::SetCursorLocked { locked }) => {
                                    {
                                        let mut guard =
                                            state_ref.lock().expect("ipc snapshot mutex");
                                        guard.config.cursor_locked = locked;
                                    }
                                    let cfg = tell_sessions(&state_ref, |reply| {
                                        DaemonCommand::SetCursorLocked { locked, reply }
                                    })
                                    .await;
                                    let _ = conn.send(&IpcResponse::Config(cfg)).await;
                                }
                                Ok(IpcRequest::SetDirectP2p { enabled }) => {
                                    enum P2pReqAction {
                                        Reject(String),
                                        Noop(DaemonConfigSummary),
                                        Dispatch(mpsc::Sender<DaemonCommand>, DaemonConfigSummary),
                                    }
                                    let action = {
                                        let mut guard =
                                            state_ref.lock().expect("ipc snapshot mutex");
                                        if enabled {
                                            if guard.cmd_tx.is_none() {
                                                P2pReqAction::Reject(
                                                    "Connect to a peer PC first before enabling Direct P2P.".into(),
                                                )
                                            } else if !guard.p2p_local_cap.supported {
                                                P2pReqAction::Reject(format!(
                                                    "This PC does not support Wi-Fi Direct P2P ({}).",
                                                    guard.p2p_local_cap.reason
                                                ))
                                            } else if !guard
                                                .p2p_remote_cap
                                                .as_ref()
                                                .is_some_and(|c| c.supported)
                                            {
                                                let why = guard
                                                    .p2p_remote_cap
                                                    .as_ref()
                                                    .map(|c| c.reason.as_str())
                                                    .unwrap_or("peer scan pending");
                                                P2pReqAction::Reject(format!(
                                                    "Target PC does not support Wi-Fi Direct P2P ({why})."
                                                ))
                                            } else if guard.config.p2p_active
                                                || guard.p2p_connecting
                                            {
                                                P2pReqAction::Noop(guard.config.clone())
                                            } else {
                                                guard.start_p2p();
                                                P2pReqAction::Dispatch(
                                                    guard.cmd_tx.clone().expect("checked"),
                                                    guard.config.clone(),
                                                )
                                            }
                                        } else if let Some(tx) = guard.cmd_tx.clone() {
                                            guard.config.p2p_enabled = false;
                                            guard.p2p_connecting = false;
                                            guard.refresh_p2p_status();
                                            P2pReqAction::Dispatch(tx, guard.config.clone())
                                        } else {
                                            guard.config.p2p_enabled = false;
                                            guard.config.p2p_active = false;
                                            guard.p2p_connecting = false;
                                            guard.refresh_p2p_status();
                                            P2pReqAction::Noop(guard.config.clone())
                                        }
                                    };
                                    match action {
                                        P2pReqAction::Reject(msg) => {
                                            let _ = conn.send(&IpcResponse::Error(msg)).await;
                                        }
                                        P2pReqAction::Noop(cfg) => {
                                            let _ = conn.send(&IpcResponse::Config(cfg)).await;
                                        }
                                        P2pReqAction::Dispatch(tx, cfg) => {
                                            let _ = tx
                                                .send(DaemonCommand::SetDirectP2p { enabled })
                                                .await;
                                            let _ = conn.send(&IpcResponse::Config(cfg)).await;
                                        }
                                    }
                                }
                                Ok(IpcRequest::HoldDrivers { hold }) => {
                                    if !hold {
                                        update_local_devices(&state_ref).await;
                                    }
                                    let sessions = state_ref
                                        .lock()
                                        .expect("ipc snapshot mutex")
                                        .all_sessions();
                                    for tx in sessions {
                                        let (reply, done) = oneshot::channel();
                                        let command = DaemonCommand::HoldDrivers { hold, reply };
                                        if tx.send(command).await.is_ok() {
                                            let _ = done.await;
                                        }
                                    }
                                    let _ = conn
                                        .send(&IpcResponse::Ok {
                                            message: "Drivers updated.".into(),
                                        })
                                        .await;
                                }
                                Ok(IpcRequest::ScanDirectLink) => {
                                    let display_name = {
                                        state_ref
                                            .lock()
                                            .expect("ipc snapshot mutex")
                                            .config
                                            .display_name
                                            .clone()
                                    };
                                    let probed = tokio::task::spawn_blocking(move || {
                                        probe_local_p2p_capability(&display_name)
                                    })
                                    .await
                                    .unwrap_or_default();
                                    let cmd_tx = {
                                        let mut guard =
                                            state_ref.lock().expect("ipc snapshot mutex");
                                        guard.p2p_local_cap = probed;
                                        guard.refresh_p2p_status();
                                        guard.cmd_tx.clone()
                                    };
                                    if let Some(tx) = cmd_tx {
                                        let _ = tx.send(DaemonCommand::ResyncP2pCapability).await;
                                    }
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
                                Ok(IpcRequest::SetWindowStreaming {
                                    enabled,
                                    drag_to_stream,
                                    quality_preset,
                                }) => {
                                    let canonical_preset =
                                        StreamQualityPreset::from_str_lossy(&quality_preset)
                                            .to_string();
                                    let (cmd_tx, cfg) = {
                                        let mut guard =
                                            state_ref.lock().expect("ipc snapshot mutex");
                                        guard.config.window_streaming_enabled = enabled;
                                        guard.config.drag_to_stream_enabled = drag_to_stream;
                                        guard.config.stream_quality_preset =
                                            canonical_preset.clone();
                                        if !enabled {
                                            guard.active_streams.clear();
                                        }
                                        (guard.cmd_tx.clone(), guard.config.clone())
                                    };
                                    persist_state_prefs(&state_ref);
                                    if let Some(tx) = cmd_tx {
                                        let (reply_tx, reply_rx) = oneshot::channel();
                                        if tx
                                            .send(DaemonCommand::SetWindowStreaming {
                                                enabled,
                                                drag_to_stream,
                                                quality_preset: canonical_preset,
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
                                Ok(IpcRequest::StartWindowStream { window_id }) => {
                                    let (cmd_tx, stream_enabled) = {
                                        let guard = state_ref.lock().expect("ipc snapshot mutex");
                                        (
                                            guard.cmd_tx.clone(),
                                            guard.config.window_streaming_enabled,
                                        )
                                    };
                                    let resp = if !stream_enabled {
                                        IpcResponse::Error(
                                            "Streaming is off. Turn it on in Settings first."
                                                .into(),
                                        )
                                    } else if let Some(tx) = cmd_tx {
                                        let (reply_tx, reply_rx) = oneshot::channel();
                                        if tx
                                            .send(DaemonCommand::StartWindowStream {
                                                window_id,
                                                reply: reply_tx,
                                            })
                                            .await
                                            .is_ok()
                                        {
                                            match reply_rx.await {
                                                Ok(Ok(stream_id)) => IpcResponse::Ok {
                                                    message: format!(
                                                        "Started window stream #{stream_id}."
                                                    ),
                                                },
                                                Ok(Err(err)) => IpcResponse::Error(err),
                                                Err(_) => IpcResponse::Error(
                                                    "Stream request cancelled.".into(),
                                                ),
                                            }
                                        } else {
                                            IpcResponse::Error("Active session closed.".into())
                                        }
                                    } else {
                                        IpcResponse::Error(
                                            "Connect to another PC first before streaming a window."
                                                .into(),
                                        )
                                    };
                                    let _ = conn.send(&resp).await;
                                }
                                Ok(IpcRequest::OpenPeerWindow { window_id }) => {
                                    let cmd_tx = state_ref
                                        .lock()
                                        .expect("ipc snapshot mutex")
                                        .cmd_tx
                                        .clone();
                                    let (reply_tx, reply_rx) = oneshot::channel();
                                    let sent = match cmd_tx {
                                        Some(tx) => tx
                                            .send(DaemonCommand::OpenPeerWindow {
                                                window_id,
                                                reply: reply_tx,
                                            })
                                            .await
                                            .is_ok(),
                                        None => false,
                                    };
                                    let resp = if !sent {
                                        IpcResponse::Error("Connect to another PC first.".into())
                                    } else {
                                        match tokio::time::timeout(Duration::from_secs(5), reply_rx)
                                            .await
                                        {
                                            Ok(Ok(Ok(()))) => IpcResponse::Ok {
                                                message: "Opening the app on this PC.".into(),
                                            },
                                            Ok(Ok(Err(err))) => IpcResponse::Error(err),
                                            Ok(Err(_)) => IpcResponse::Error(
                                                "The connection to the other PC closed.".into(),
                                            ),
                                            Err(_) => IpcResponse::Error(
                                                "The other PC did not answer.".into(),
                                            ),
                                        }
                                    };
                                    let _ = conn.send(&resp).await;
                                }
                                Ok(IpcRequest::StartDisplayStream { monitor_id }) => {
                                    let (cmd_tx, stream_enabled) = {
                                        let guard = state_ref.lock().expect("ipc snapshot mutex");
                                        (
                                            guard.cmd_tx.clone(),
                                            guard.config.window_streaming_enabled,
                                        )
                                    };
                                    let resp = if !stream_enabled {
                                        IpcResponse::Error(
                                            "Streaming is off. Turn it on in Settings first."
                                                .into(),
                                        )
                                    } else if let Some(tx) = cmd_tx {
                                        let (reply_tx, reply_rx) = oneshot::channel();
                                        if tx
                                            .send(DaemonCommand::StartDisplayStream {
                                                monitor_id,
                                                reply: reply_tx,
                                            })
                                            .await
                                            .is_ok()
                                        {
                                            match reply_rx.await {
                                                Ok(Ok(stream_id)) => IpcResponse::Ok {
                                                    message: format!(
                                                        "Display stream #{stream_id} started."
                                                    ),
                                                },
                                                Ok(Err(err)) => IpcResponse::Error(err),
                                                Err(_) => IpcResponse::Error(
                                                    "Display stream request cancelled.".into(),
                                                ),
                                            }
                                        } else {
                                            IpcResponse::Error("Active session closed.".into())
                                        }
                                    } else {
                                        IpcResponse::Error(
                                            "Connect to another PC first before extending a display."
                                                .into(),
                                        )
                                    };
                                    let _ = conn.send(&resp).await;
                                }
                                Ok(IpcRequest::RefreshDisplayOutputs) => {
                                    let (count, state) = refresh_display_state(&state_ref).await;
                                    let _ = conn
                                        .send(&IpcResponse::Ok {
                                            message: format!(
                                                "{count} display(s). {}",
                                                state.summary()
                                            ),
                                        })
                                        .await;
                                }
                                Ok(IpcRequest::ExtendVirtualDisplay) => {
                                    let resp = match turn_on_virtual_display(&state_ref).await {
                                        Ok(message) => IpcResponse::Ok { message },
                                        Err(err) => IpcResponse::Error(err),
                                    };
                                    refresh_display_state(&state_ref).await;
                                    let _ = conn.send(&resp).await;
                                }
                                Ok(IpcRequest::DetachVirtualDisplay) => {
                                    let resp = match stop_and_detach(&state_ref).await {
                                        Ok(message) => IpcResponse::Ok { message },
                                        Err(err) => IpcResponse::Error(err),
                                    };
                                    refresh_display_state(&state_ref).await;
                                    let _ = conn.send(&resp).await;
                                }
                                Ok(IpcRequest::StopWindowStream { stream_id }) => {
                                    let cmd_tx = {
                                        state_ref.lock().expect("ipc snapshot mutex").cmd_tx.clone()
                                    };
                                    let resp = if let Some(tx) = cmd_tx {
                                        let (reply_tx, reply_rx) = oneshot::channel();
                                        if tx
                                            .send(DaemonCommand::StopWindowStream {
                                                stream_id,
                                                reply: reply_tx,
                                            })
                                            .await
                                            .is_ok()
                                        {
                                            match reply_rx.await {
                                                Ok(0) => IpcResponse::Ok {
                                                    message: "No matching active window streams."
                                                        .into(),
                                                },
                                                Ok(n) => IpcResponse::Ok {
                                                    message: format!(
                                                        "Stopped {n} window stream(s)."
                                                    ),
                                                },
                                                Err(_) => IpcResponse::Error(
                                                    "Stop stream command cancelled.".into(),
                                                ),
                                            }
                                        } else {
                                            IpcResponse::Ok {
                                                message: "No active streams.".into(),
                                            }
                                        }
                                    } else {
                                        IpcResponse::Ok {
                                            message: "No active streams.".into(),
                                        }
                                    };
                                    let _ = conn.send(&resp).await;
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
                                Ok(IpcRequest::ListStreamedWindows) => {
                                    let resp = {
                                        let guard = state_ref.lock().expect("ipc snapshot mutex");
                                        IpcResponse::StreamedWindows {
                                            local_peer_id: guard.local_peer_id,
                                            windows: guard.streamed_windows.clone(),
                                        }
                                    };
                                    let _ = conn.send(&resp).await;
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
                                    let snapshot = {
                                        let guard = state_ref.lock().expect("ipc snapshot mutex");
                                        let store_guard =
                                            store_ref.lock().expect("secret store mutex");
                                        build_setup_state(&guard, store_guard.as_ref())
                                    };
                                    let _ = conn
                                        .send(&IpcResponse::Monitors {
                                            monitors: snapshot.monitors,
                                            links: snapshot.links,
                                        })
                                        .await;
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
                                    let session = {
                                        let mut guard =
                                            state_ref.lock().expect("ipc snapshot mutex");
                                        let (peer, edge) = if source_peer == guard.local_peer_id {
                                            (target_peer, source_edge)
                                        } else {
                                            (source_peer, source_edge.opposite())
                                        };
                                        guard.preferred_edge = Some(edge);
                                        guard.peers.set_edge(peer, edge);
                                        guard.session_with(peer)
                                    };
                                    persist_state_prefs(&state_ref);
                                    if let Some(tx) = session {
                                        let (reply, done) = oneshot::channel();
                                        let _ = tx
                                            .send(DaemonCommand::SetMonitorLink { link, reply })
                                            .await;
                                        let _ = done.await;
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
                                    // An unpaired peer must not keep controlling this PC.
                                    let active_tx = matches!(removed, Ok(true))
                                        .then(|| {
                                            let guard =
                                                state_ref.lock().expect("ipc snapshot mutex");
                                            guard.session_with(peer_id)
                                        })
                                        .flatten();
                                    if let Some(tx) = active_tx {
                                        let _ = tx.send(DaemonCommand::Disconnect).await;
                                    }
                                    let resp = match removed {
                                        Ok(true) => {
                                            let mut guard =
                                                state_ref.lock().expect("ipc snapshot mutex");
                                            guard.peers.forget(peer_id);
                                            guard.peers.set_wake_adapters(peer_id, Vec::new());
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
                                    persist_state_prefs(&state_ref);
                                    let _ = conn.send(&resp).await;
                                }
                                Ok(IpcRequest::WakePeer { peer_id }) => {
                                    let resp = match wake_peer(&state_ref, peer_id).await {
                                        Ok(message) => IpcResponse::Ok { message },
                                        Err(err) => IpcResponse::Error(err),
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
    let local_p2p_cap = probe_local_p2p_capability(&args.display_name);
    // Looking for encoders can take seconds, so the answer comes later.
    let local_stream_cap = StreamCapabilities {
        supported: false,
        hw_encoder: false,
        encoder_name: String::new(),
        summary: "Looking for a video encoder".into(),
    };
    let canonical_stream_preset =
        StreamQualityPreset::from_str_lossy(&prefs.stream_quality_preset).to_string();
    let daemon_cfg = DaemonConfigSummary {
        display_name: args.display_name.clone(),
        listen_port: args.listen_port,
        udp_port: args.udp_port,
        clipboard_enabled: effective_clipboard,
        unified_alt_tab: effective_unified,
        network_profile: format!("{profile:?}"),
        dpi_scaling_enabled: prefs.dpi_scaling_enabled,
        mouse_sensitivity_pct: prefs.mouse_sensitivity_pct.clamp(25, 400),
        cursor_locked: false,
        p2p_enabled: false,
        p2p_active: false,
        window_streaming_enabled: prefs.window_streaming_enabled,
        drag_to_stream_enabled: prefs.drag_to_stream_enabled,
        stream_quality_preset: canonical_stream_preset,
        options: prefs.options,
    };
    let mut initial_state = IpcSnapshotState::new(
        local_peer_id,
        local_addresses,
        daemon_cfg.clone(),
        prefs.preferred_edge,
        args.ephemeral,
        local_p2p_cap,
        local_stream_cap,
    );
    initial_state.peers = prefs.peers;
    if prefs.options.connect_on_start {
        let guard = store.lock().expect("secret store mutex");
        initial_state
            .peers
            .known
            .retain(|p| PinnedPeerStore::is_pinned(guard.as_ref(), &p.peer_id).unwrap_or(false));
    } else {
        initial_state.peers.known.clear();
    }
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

    // A previous run that was killed can leave the virtual monitor extended with windows on it.
    // Skip when another instance is already serving, since it may be streaming right now.
    if vdd_marker_set() && IpcClient::connect(DEFAULT_IPC_ENDPOINT).await.is_err() {
        release_virtual_display().await;
    }

    let ipc_state = Arc::new(Mutex::new(initial_state));
    {
        let state = Arc::clone(&ipc_state);
        tokio::task::spawn_blocking(move || {
            let found = probe_local_stream_capabilities();
            state.lock().expect("ipc snapshot mutex").stream_cap = found;
        });
    }
    let display_changes = watch_display_changes();
    {
        let state = Arc::clone(&ipc_state);
        tokio::spawn(async move {
            refresh_display_state(&state).await;
            while display_changes.recv_async().await.is_ok() {
                tokio::time::sleep(Duration::from_millis(600)).await;
                while display_changes.try_recv().is_ok() {}
                refresh_display_state(&state).await;
            }
        });
    }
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
                            .map(|a| SocketAddr::new(a.ip(), ep.control_port))
                        {
                            let mut guard = disc_ipc.lock().expect("ipc snapshot mutex");
                            guard.discovered_peers.retain(|d| d.peer_id != ep.peer_id);
                            // Anyone on the network can announce as many as they like.
                            if guard.discovered_peers.len() >= MAX_DISCOVERED {
                                continue;
                            }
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

    let app = Arc::new(App {
        local_peer_id,
        keypair: identity.keypair,
        wifi: Arc::new(WifiRadio::new(args.listen_port)),
        args,
        config,
        state: ipc_state,
        store,
        overlay_tx,
        file_links: FileLinks::default(),
        input: InputHub::new(create_platform_capture),
        window_changes: WindowChanges::default(),
        shutdown_flag,
        shutdown,
        paired_unasked: AtomicBool::new(false),
    });

    {
        let state = Arc::clone(&app.state);
        tokio::spawn(async move {
            const NETWORK_EVERY: Duration = Duration::from_secs(10);
            let mut network_at = Instant::now();
            loop {
                update_local_devices(&state).await;
                if network_at.elapsed() >= NETWORK_EVERY {
                    update_network(&state).await;
                    network_at = Instant::now();
                }
                let connected = !state
                    .lock()
                    .expect("ipc snapshot mutex")
                    .all_sessions()
                    .is_empty();
                tokio::time::sleep(Duration::from_secs(if connected { 2 } else { 10 })).await;
            }
        });
    }

    if let Some(target_addr) = app.args.connect {
        app.connect_once(target_addr).await;
    } else {
        app.serve_peers().await;
    }

    app.close_direct_link().await;
    let _ = discovery.stop();
}

/// What all sessions share.
struct App {
    local_peer_id: PeerId,
    keypair: StaticKeypair,
    args: DaemonArgs,
    config: HybridConfig,
    /// Of the main session. See [`IpcSnapshotState::others`].
    state: SharedState,
    store: Arc<Mutex<Box<dyn SecretStore>>>,
    overlay_tx: flume::Sender<OverlayIpcEvent>,
    /// For direct links between two PCs.
    wifi: Arc<dyn Radio>,
    file_links: FileLinks,
    input: InputHub,
    window_changes: WindowChanges,
    shutdown_flag: Arc<AtomicBool>,
    shutdown: Arc<Notify>,
    /// `--pair` has let a new PC in.
    paired_unasked: AtomicBool,
}

/// Tells every session when windows on this PC change. A process can only have one watcher, so it
/// starts with the first session and stays.
#[derive(Default)]
struct WindowChanges {
    sessions: Arc<Mutex<Vec<flume::Sender<()>>>>,
    #[cfg(target_os = "windows")]
    watcher: Mutex<Option<kvm_window_mgr::windows::WindowsWindowWatcher>>,
}

impl WindowChanges {
    fn subscribe(&self) -> flume::Receiver<()> {
        // One waiting note is enough, it means "look again".
        let (tx, rx) = flume::bounded(1);
        self.sessions
            .lock()
            .expect("window changes poisoned")
            .push(tx);
        #[cfg(target_os = "windows")]
        {
            let mut watcher = self.watcher.lock().expect("window changes poisoned");
            if watcher.is_none()
                && let Ok((started, events)) =
                    kvm_window_mgr::windows::WindowsWindowWatcher::start()
            {
                *watcher = Some(started);
                let sessions = Arc::clone(&self.sessions);
                std::thread::spawn(move || {
                    while events.recv().is_ok() {
                        sessions
                            .lock()
                            .expect("window changes poisoned")
                            .retain(|tx| {
                                !matches!(
                                    tx.try_send(()),
                                    Err(flume::TrySendError::Disconnected(()))
                                )
                            });
                    }
                });
            }
        }
        rx
    }
}

/// A session that is ready, and the address if this PC dialed it.
type NewSession = (HybridSession, Option<SocketAddr>);

enum PeerEvent {
    Connected(NewSession),
    /// A reconnect attempt is over.
    Dialed(PeerId, Option<NewSession>),
    Ended(PeerId),
}

/// A PC with a running session.
struct LivePeer {
    /// Takes the session that replaces the running one.
    next: flume::Sender<NewSession>,
    /// The other end, for what comes in while the session ends.
    left: NextSession,
    dialed_by: PeerId,
    since: Instant,
}

/// Where a running session gets the one that takes its place.
#[derive(Clone)]
struct NextSession {
    arrived: flume::Receiver<NewSession>,
    /// Both PCs agreed on a new session, for example over a direct link.
    expected: Arc<AtomicBool>,
}

impl NextSession {
    fn channel() -> (flume::Sender<NewSession>, Self) {
        let (next, arrived) = flume::unbounded();
        let expected = Arc::default();
        (next, Self { arrived, expected })
    }

    async fn within(&self, limit: Duration) -> Option<NewSession> {
        tokio::time::timeout(limit, self.arrived.recv_async())
            .await
            .ok()
            .and_then(Result::ok)
    }
}

/// Attempts to connect to a PC again.
struct Reconnect {
    attempt: u32,
    backoff: Duration,
    /// `None` while an attempt is running.
    next_at: Option<Instant>,
}

const ANY_UDP_PORT: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
const READY: &str = "Ready. Pick a PC or accept a connection.";
const OLD_VERSION: &str = "the other PC has an older version of Yest KVM, update it to pair";
/// Connections that may be in a handshake at once. A PC needs one, and one more per video.
const MAX_HANDSHAKES: usize = 32;
/// PCs offered in Settings.
const MAX_DISCOVERED: usize = 64;
/// Time for the users of both PCs to compare the codes.
const PAIRING_LIMIT: Duration = Duration::from_secs(90);

/// Numbers a connection attempt, for [`PendingPairingState`].
fn next_attempt() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// What to tell the user about a failed connection.
fn connect_failure(addr: SocketAddr, err: &TransportError) -> String {
    use std::io::ErrorKind;
    match err {
        TransportError::Io(e) if e.kind() == ErrorKind::ConnectionRefused => {
            format!("{addr} refused the connection. Yest KVM may not be running there.")
        }
        TransportError::Io(e)
            if matches!(
                e.kind(),
                ErrorKind::TimedOut | ErrorKind::HostUnreachable | ErrorKind::NetworkUnreachable
            ) =>
        {
            format!(
                "No answer from {addr}. Check that Yest KVM is running on that PC, that both PCs are on the same \
                 network and that the firewall there allows it."
            )
        }
        _ => format!("Connect to {addr} failed: {err}"),
    }
}

/// Why connecting to `addr` as well makes no sense.
fn connect_refusal(state: &IpcSnapshotState, addr: SocketAddr) -> Option<String> {
    if state.connected_peers().len() >= MAX_PEERS {
        return Some(format!(
            "Already connected to {MAX_PEERS} PCs. Disconnect one first."
        ));
    }
    let known = |p: &&LastPeer| p.addr.ip() == addr.ip() && state.is_connected_to(p.peer_id);
    (state.peers.known.iter().any(|p| known(&p))).then(|| "Already connected to that PC.".into())
}

impl App {
    fn lock(&self) -> std::sync::MutexGuard<'_, IpcSnapshotState> {
        self.state.lock().expect("ipc snapshot mutex")
    }

    /// Brings the Wi-Fi of this PC back to how it was before a direct link.
    async fn close_direct_link(&self) {
        run_in_time(&*self.wifi, LinkStep::Stop { finished: true }).await;
    }

    fn stopping(&self) -> bool {
        self.shutdown_flag.load(Ordering::Acquire)
    }

    fn is_paired(&self, peer: PeerId) -> bool {
        let store = self.store.lock().expect("secret store mutex");
        PinnedPeerStore::is_pinned(store.as_ref(), &peer).unwrap_or(false)
    }

    /// `--connect`: one session with one PC, then the end.
    async fn connect_once(self: &Arc<Self>, target_addr: SocketAddr) {
        let app = Arc::clone(self);
        let policy = PeerAuthPolicy::TofuPairing(Arc::new(move |remote_pub, code| {
            if app.is_paired(PeerId::from_bytes(*remote_pub)) {
                return Decision::Allow;
            }
            let Some(code) = code else {
                return Decision::Refuse(OLD_VERSION);
            };
            tracing::info!(%code, "pairing code, compare it with the other PC");
            if app.args.pair {
                Decision::Allow
            } else {
                Decision::Refuse("that PC is not paired with this one, add --pair to do that")
            }
        }));
        match self.dial(target_addr, policy).await {
            Ok(session) => {
                let (_next, replaced) = NextSession::channel();
                watched(run_active_session(
                    (session, Some(target_addr)),
                    self,
                    None,
                    &replaced,
                    false,
                ))
                .await;
            }
            Err(err) => {
                tracing::error!(%err, %target_addr, "failed connecting to peer");
                self.lock().last_error = Some(connect_failure(target_addr, &err));
            }
        }
    }

    async fn dial(
        &self,
        addr: SocketAddr,
        policy: PeerAuthPolicy,
    ) -> Result<HybridSession, TransportError> {
        HybridSession::connect_pairing(
            addr,
            ANY_UDP_PORT,
            &self.keypair,
            &self.args.display_name,
            policy,
            self.config,
        )
        .await
    }

    /// Opens the port for the other PCs, or waits until it is free: a copy of Yest KVM that was
    /// just closed can still have it. `None` when the app ends first.
    async fn listen(&self) -> Option<HybridListener> {
        const CLOSING: Duration = Duration::from_secs(3);
        let start = Instant::now();
        let mut told = false;
        // From outside, a test would make Windows ask about its firewall.
        let ip = if cfg!(test) {
            Ipv4Addr::LOCALHOST
        } else {
            Ipv4Addr::UNSPECIFIED
        };
        let any = |port| SocketAddr::new(IpAddr::V4(ip), port);
        while !self.stopping() {
            let bound = HybridListener::bind(
                any(self.args.listen_port),
                any(self.args.udp_port),
                self.keypair.clone(),
                &self.args.display_name,
                self.config,
            )
            .await;
            match bound {
                Ok(listener) => {
                    if told {
                        self.lock().last_error = None;
                    }
                    return Some(listener);
                }
                Err(err) if !told && start.elapsed() >= CLOSING => {
                    let port = self.args.listen_port;
                    tracing::error!(%err, port, "can't listen, trying again until it works");
                    let mut guard = self.lock();
                    guard.last_error = Some(format!(
                        "Port {port} is used by another program, so no PC can connect. Yest KVM \
                         may be open twice."
                    ));
                    guard.connection_status = format!("Waiting for port {port}.");
                    told = true;
                }
                Err(_) => {}
            }
            tokio::select! {
                () = self.shutdown.notified() => {}
                () = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
        }
        None
    }

    /// Accepts and makes connections until the app ends, with one session per PC.
    async fn serve_peers(self: &Arc<Self>) {
        let Some(listener) = self.listen().await.map(Arc::new) else {
            return;
        };

        let (standby_tx, mut standby_rx) = mpsc::channel::<StandbyCommand>(16);
        {
            let mut guard = self.lock();
            guard.standby_tx = Some(standby_tx);
            guard.connection_status = READY.into();
        }
        let (events, mut happened) = mpsc::channel::<PeerEvent>(16);
        let accepting =
            tokio::spawn(Arc::clone(self).accept_peers(listener.clone(), events.clone()));
        let video = listener
            .local_tcp_addr()
            .ok()
            .map(|a| (listener.video_broker(), a.port()));

        let mut live: HashMap<PeerId, LivePeer> = HashMap::new();
        let mut reconnects: HashMap<PeerId, Reconnect> = HashMap::new();
        let mut reconnect_tick = tokio::time::interval(Duration::from_millis(250));
        while !self.stopping() {
            tokio::select! {
                () = self.shutdown.notified() => {}
                Some(event) = happened.recv() => match event {
                    PeerEvent::Connected(new) => {
                        self.take_session(new, &mut live, &video, &events);
                    }
                    PeerEvent::Dialed(peer, new) => {
                        // The user may have clicked Disconnect during the attempt.
                        if let Some(new) = new.filter(|_| self.lock().peers.wants(peer)) {
                            reconnects.remove(&peer);
                            self.take_session(new, &mut live, &video, &events);
                        } else if let Some(reconnect) = reconnects.get_mut(&peer) {
                            reconnect.attempt += 1;
                            reconnect.backoff =
                                (reconnect.backoff * 2).min(Duration::from_secs(15));
                            reconnect.next_at = Some(Instant::now() + reconnect.backoff);
                        }
                    }
                    PeerEvent::Ended(peer) => {
                        reconnects.remove(&peer);
                        self.lock().clear_session(peer);
                        if let Some(ended) = live.remove(&peer)
                            && let Ok(new) = ended.left.arrived.try_recv()
                        {
                            self.take_session(new, &mut live, &video, &events);
                        }
                    }
                },
                Some(StandbyCommand::Connect(addr)) = standby_rx.recv() => {
                    let (app, events) = (Arc::clone(self), events.clone());
                    tokio::spawn(async move {
                        if let Some(session) = app.connect_for_user(addr).await {
                            let _ = events.send(PeerEvent::Connected((session, Some(addr)))).await;
                        }
                    });
                }
                _ = reconnect_tick.tick() => {
                    self.reconnect_lost_peers(&live, &mut reconnects, &events);
                }
            }
        }
        accepting.abort();
        // Every session puts back the windows and monitors it changed.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        while !live.is_empty() {
            match tokio::time::timeout_at(deadline, happened.recv()).await {
                Ok(Some(PeerEvent::Ended(peer))) => drop(live.remove(&peer)),
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
    }

    /// Starts a session, or gives it to the one that is running with the same PC.
    fn take_session(
        self: &Arc<Self>,
        new: NewSession,
        live: &mut HashMap<PeerId, LivePeer>,
        video: &Option<(VideoStreamBroker, u16)>,
        events: &mpsc::Sender<PeerEvent>,
    ) {
        let peer = new.0.peer_id();
        let dialed_by = if new.0.is_initiator() {
            self.local_peer_id
        } else {
            peer
        };
        if peer == self.local_peer_id {
            self.lock().last_error = Some("That is this PC.".into());
            return;
        }
        if let Some(running) = live.get(&peer) {
            let expected = running.left.expected.load(Ordering::Acquire);
            if expected || replaces(dialed_by, running.dialed_by, running.since.elapsed()) {
                let _ = running.next.send(new);
            }
            return;
        }
        if live.len() >= MAX_PEERS {
            tracing::warn!(peer = %peer.short_hex(), "refused, connected to the most PCs already");
            // Tells the other PC not to try again.
            let _ = new.0.send_control(ControlMessage::SessionEnd);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(250)).await;
                new.0.close();
            });
            return;
        }

        let (next, left) = NextSession::channel();
        live.insert(
            peer,
            LivePeer {
                next,
                left: left.clone(),
                dialed_by,
                since: Instant::now(),
            },
        );
        /// Reports the end of the session, also when its thread panics.
        struct Ended(PeerId, mpsc::Sender<PeerEvent>);
        impl Drop for Ended {
            fn drop(&mut self) {
                let _ = self.1.blocking_send(PeerEvent::Ended(self.0));
            }
        }
        let ended = Ended(peer, events.clone());
        let (app, video) = (Arc::clone(self), video.clone());
        let runtime = tokio::runtime::Handle::current();
        // A thread of its own, so that slow work for one PC doesn't hold up the mouse of another.
        let started = std::thread::Builder::new()
            .name("yestkvm-session".into())
            .spawn(move || {
                let ended = ended;
                runtime.block_on(app.serve_peer(new, video, &left));
                drop(ended);
            });
        if let Err(err) = started {
            tracing::error!(%err, "could not start a thread for the session");
        }
    }

    async fn accept_peers(
        self: Arc<Self>,
        listener: Arc<HybridListener>,
        events: mpsc::Sender<PeerEvent>,
    ) {
        let handshakes = Arc::new(Semaphore::new(MAX_HANDSHAKES));
        loop {
            let (stream, addr) = match listener.accept_socket().await {
                Ok(accepted) => accepted,
                Err(err) => {
                    tracing::warn!(%err, "could not accept a connection");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            };
            let Ok(handshake) = Arc::clone(&handshakes).try_acquire_owned() else {
                tracing::warn!(%addr, "refused, too many connections are being set up");
                continue;
            };
            let (app, listener, events) = (Arc::clone(&self), listener.clone(), events.clone());
            tokio::spawn(async move {
                let _handshake = handshake;
                let attempt = next_attempt();
                let policy = app.incoming_policy(attempt);
                let answer = listener.answer(stream, addr, policy);
                let answered = tokio::time::timeout(PAIRING_LIMIT, answer).await;
                app.end_prompt(attempt);
                match answered {
                    Ok(Ok(Some(session))) => {
                        let _ = events.send(PeerEvent::Connected((session, None))).await;
                    }
                    Ok(Ok(None)) => {}
                    Ok(Err(err)) => {
                        tracing::warn!(%err, "incoming connection failed");
                        let mut guard = app.lock();
                        guard.last_error = Some(format!("Incoming connection failed: {err}"));
                        if guard.connected_peers().is_empty() {
                            guard.connection_status = "Ready. Waiting for a PC to connect.".into();
                        }
                    }
                    Err(_) => tracing::warn!(%addr, "incoming connection timed out"),
                }
            });
        }
    }

    /// Lets paired PCs in and asks the user about others.
    fn incoming_policy(self: &Arc<Self>, attempt: u64) -> PeerAuthPolicy {
        let app = Arc::clone(self);
        PeerAuthPolicy::TofuPairing(Arc::new(move |remote_pub, code| {
            let peer_id = PeerId::from_bytes(*remote_pub);
            if app.is_paired(peer_id) {
                return Decision::Allow;
            }
            let Some(code) = code else {
                return Decision::Refuse(OLD_VERSION);
            };
            tracing::info!(%code, peer = %peer_id.short_hex(), "a new PC wants to pair");
            // Only the first one, or everybody on the network could get in while this runs.
            if app.args.pair && !app.paired_unasked.swap(true, Ordering::AcqRel) {
                return Decision::Allow;
            }
            app.ask_user(
                attempt,
                PendingPairingInfo {
                    peer_id,
                    display_name: format!("PC {}", peer_id.short_hex()),
                    tofu_code: code.to_string(),
                    incoming: true,
                    confirmed: false,
                },
            )
        }))
    }

    /// Shows the code in the settings window, which also has the buttons for the answer.
    fn ask_user(&self, attempt: u64, info: PendingPairingInfo) -> Decision {
        let mut guard = self.lock();
        // The user's own attempt goes first, others have to wait.
        if info.incoming && guard.pending_pairing.is_some() {
            return Decision::Refuse("another pairing request is waiting for an answer");
        }
        guard.last_error = None;
        guard.connection_status = format!("Compare the pairing code {}", info.tofu_code);
        let (answer, answered) = flume::bounded(1);
        guard.pending_pairing = Some(PendingPairingState {
            attempt,
            info,
            answer: Some(answer),
        });
        Decision::Ask(answered)
    }

    fn end_prompt(&self, attempt: u64) {
        let mut guard = self.lock();
        if (guard.pending_pairing.as_ref()).is_some_and(|p| p.attempt == attempt) {
            guard.pending_pairing = None;
        }
    }

    /// The user picked a PC to connect to.
    async fn connect_for_user(self: &Arc<Self>, target_addr: SocketAddr) -> Option<HybridSession> {
        let app = Arc::clone(self);
        let attempt = next_attempt();
        let policy = PeerAuthPolicy::TofuPairing(Arc::new(move |remote_pub, code| {
            let peer_id = PeerId::from_bytes(*remote_pub);
            if app.is_paired(peer_id) {
                app.lock().connection_status = format!("Connecting to {target_addr}...");
                return Decision::Allow;
            }
            let Some(code) = code else {
                return Decision::Refuse(OLD_VERSION);
            };
            if app.args.pair {
                tracing::info!(%code, "pairing code, compare it with the other PC");
                return Decision::Allow;
            }
            app.ask_user(
                attempt,
                PendingPairingInfo {
                    peer_id,
                    display_name: target_addr.to_string(),
                    tofu_code: code.to_string(),
                    incoming: false,
                    confirmed: false,
                },
            )
        }));
        let dialed = tokio::time::timeout(PAIRING_LIMIT, self.dial(target_addr, policy)).await;
        self.end_prompt(attempt);
        let mut guard = self.lock();
        let (error, status) = match dialed {
            Ok(Ok(session)) => return Some(session),
            Ok(Err(err)) => {
                tracing::warn!(%err, %target_addr, "could not connect");
                let status = if matches!(err, TransportError::Io(_)) {
                    "Ready. Could not connect."
                } else {
                    "Ready. Connection or pairing was rejected."
                };
                (connect_failure(target_addr, &err), status)
            }
            Err(_) => (
                format!("Timed out waiting for {target_addr}"),
                "Ready. Connection timed out.",
            ),
        };
        guard.last_error = Some(error);
        guard.connection_status = status.into();
        None
    }

    /// Dials the PCs that should be connected and are not.
    fn reconnect_lost_peers(
        self: &Arc<Self>,
        live: &HashMap<PeerId, LivePeer>,
        reconnects: &mut HashMap<PeerId, Reconnect>,
        events: &mpsc::Sender<PeerEvent>,
    ) {
        const FIRST: Duration = Duration::from_secs(2);
        let mut guard = self.lock();
        reconnects.retain(|peer, _| guard.peers.wants(*peer) && !live.contains_key(peer));
        let lost: Vec<PeerId> = guard
            .peers
            .known
            .iter()
            .map(|p| p.peer_id)
            .filter(|p| !live.contains_key(p))
            .collect();
        for peer in lost {
            let reconnect = reconnects.entry(peer).or_insert_with(|| Reconnect {
                attempt: 0,
                backoff: FIRST,
                next_at: Some(Instant::now() + FIRST),
            });
            let announced = guard
                .discovered_peers
                .iter()
                .find(|p| p.peer_id == peer)
                .and_then(|p| p.endpoint.parse().ok());
            let Some(addr) = guard.peers.target(peer, reconnect.attempt, announced) else {
                continue;
            };
            let Some(next_at) = reconnect.next_at else {
                continue;
            };
            let wait = next_at.saturating_duration_since(Instant::now());
            if live.is_empty() && guard.pending_pairing.is_none() {
                guard.connection_status =
                    format!("Reconnecting to {addr} in {}s...", wait.as_secs());
            }
            if !wait.is_zero() {
                continue;
            }
            reconnect.next_at = None;
            let (app, events) = (Arc::clone(self), events.clone());
            tokio::spawn(async move {
                let paired = Arc::clone(&app);
                let policy = PeerAuthPolicy::PinnedOnly(Arc::new(move |id| paired.is_paired(*id)));
                let session = tokio::time::timeout(Duration::from_secs(3), app.dial(addr, policy))
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .map(|session| (session, Some(addr)));
                let _ = events.send(PeerEvent::Dialed(peer, session)).await;
            });
        }
        if live.is_empty()
            && reconnects.is_empty()
            && guard.connection_status.starts_with("Reconnecting to ")
            && guard.pending_pairing.is_none()
        {
            guard.connection_status = READY.into();
        }
    }

    /// Runs the sessions with one PC until it is gone. There can be several in a row, because
    /// switching to Wi-Fi Direct and back needs a new one.
    async fn serve_peer(
        &self,
        first: NewSession,
        video: Option<(VideoStreamBroker, u16)>,
        replaced: &NextSession,
    ) {
        let remote_static_pub = *first.0.peer_id().as_bytes();
        let dial_pinned = async |from: Option<Ipv4Addr>, to: SocketAddr| {
            let local = from.map(IpAddr::V4);
            HybridSession::connect_pinned_bound(
                local,
                to,
                SocketAddr::new(local.unwrap_or(ANY_UDP_PORT.ip()), 0),
                &self.keypair,
                &remote_static_pub,
                &self.args.display_name,
                self.config,
            )
            .await
            .map(|session| (session, Some(to)))
        };
        let mut current = Some(first);
        // Whether the session runs over a direct link.
        let mut linked = false;
        while let Some(session) = current.take() {
            replaced.expected.store(false, Ordering::Release);
            let (exit, was_main) = watched(run_active_session(
                session,
                self,
                video.clone(),
                replaced,
                linked,
            ))
            .await;
            if was_main && !matches!(exit, SessionExitReason::SwitchToDirectP2p(_)) {
                self.close_direct_link().await;
            }
            if self.stopping() {
                self.close_direct_link().await;
                return;
            }
            linked = false;
            match exit {
                SessionExitReason::SwitchToDirectP2p(link) => {
                    let (remote_addr, is_client) = (SocketAddr::V4(link.peer), link.dial);
                    {
                        let mut guard = self.lock();
                        guard.connection_status = "Switching to direct Wi-Fi...".into();
                        guard.p2p_connecting = true;
                        guard.p2p_progress = guard.connection_status.clone();
                        guard.refresh_p2p_status();
                        // A PC that was connected to does not know yet where the other one listens.
                        if let Some(lan) = &mut guard.saved_lan_addr {
                            lan.set_port(link.peer.port());
                        }
                    }
                    if is_client {
                        let deadline = Instant::now() + Duration::from_secs(12);
                        while current.is_none() && Instant::now() < deadline && !self.stopping() {
                            let dial = dial_pinned(Some(link.own), remote_addr);
                            match tokio::time::timeout(Duration::from_secs(3), dial).await {
                                Ok(Ok(session)) => current = Some(session),
                                Ok(Err(err)) => {
                                    tracing::debug!(%err, %remote_addr, "Direct P2P connect failed; retrying");
                                }
                                Err(_) => {
                                    tracing::debug!(%remote_addr, "Direct P2P connect timed out; retrying");
                                }
                            }
                            if current.is_none() {
                                tokio::time::sleep(Duration::from_millis(300)).await;
                            }
                        }
                    } else {
                        current = replaced.within(Duration::from_secs(14)).await;
                    }
                    if current.is_some() {
                        tracing::info!(%remote_addr, is_client, "Direct P2P socket handoff succeeded");
                        linked = true;
                        continue;
                    }
                    tracing::warn!("Direct P2P socket handoff failed; restoring LAN");
                    self.close_direct_link().await;
                    let lan = {
                        let mut guard = self.lock();
                        guard.end_p2p();
                        guard.last_error = Some(
                            "The direct Wi-Fi link did not hold. Switched back to the LAN.".into(),
                        );
                        guard.saved_lan_addr
                    };
                    if is_client && let Some(lan) = lan {
                        let dial = dial_pinned(None, lan);
                        current = tokio::time::timeout(Duration::from_secs(5), dial)
                            .await
                            .ok()
                            .and_then(Result::ok);
                    }
                }
                SessionExitReason::SwitchToLan {
                    lan_addr,
                    is_client,
                } => {
                    {
                        let mut guard = self.lock();
                        guard.end_p2p();
                        guard.connection_status = format!("Restoring LAN session ({lan_addr})...");
                    }
                    let limit = Duration::from_secs(6);
                    current = if is_client {
                        tokio::time::timeout(limit, dial_pinned(None, lan_addr))
                            .await
                            .ok()
                            .and_then(Result::ok)
                    } else {
                        replaced.within(limit).await
                    };
                }
                SessionExitReason::Disconnected => {
                    if was_main {
                        let mut guard = self.lock();
                        guard.end_p2p();
                        guard.p2p_remote_cap = None;
                        guard.connection_status = READY.into();
                        guard.refresh_p2p_status();
                    }
                    current = replaced.arrived.try_recv().ok();
                }
            }
        }
    }
}

fn sync_ipc_snapshot(
    ipc_state: &SharedState,
    coordinator: &SessionCoordinator,
    local_peer_id: PeerId,
    remote_peer_id: PeerId,
    remote_name: &str,
    active_streams: Vec<ActiveStreamIpcItem>,
) {
    if let Ok(mut guard) = ipc_state.lock() {
        let _ = local_peer_id;
        guard.connected_peer = Some(remote_peer_id);
        guard.active_peer = coordinator.is_forwarding_active().then_some(remote_peer_id);
        guard.config.clipboard_enabled = coordinator.is_clipboard_enabled();
        guard.config.unified_alt_tab = coordinator.is_unified_alt_tab();
        guard.config.cursor_locked = coordinator.is_cursor_locked();
        guard.config.window_streaming_enabled = coordinator.is_window_streaming_enabled();
        guard.config.drag_to_stream_enabled = coordinator.is_drag_to_stream_enabled();
        guard.active_streams = active_streams;
        guard.streamed_windows = coordinator.switcher().streamed_windows();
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
        let place = guard.edge_of(remote_peer_id);
        guard.links = coordinator.topology().links().to_vec();
        if guard.edge_of(remote_peer_id) != place {
            guard.placed_at = Some(Instant::now());
        }
        guard.diagnostics = coordinator.diagnostics_snapshot(remote_name);
        guard.refresh_p2p_status();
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

struct PendingOutboundOffer {
    stream_id: u64,
    target: StreamTarget,
    is_extended_virtual: bool,
    /// Monitor device path when the target is a display.
    display_path: Option<String>,
    title: String,
    app_name: String,
    enc_w: u32,
    enc_h: u32,
    preset: StreamQualityPreset,
    stream_key: [u8; 32],
    auth_token: [u8; 32],
    broker_registered: bool,
    answered: bool,
    pending_socket: Option<TcpStream>,
}

struct InboundOfferMeta {
    stream_id: u64,
    window_id: WindowId,
    is_display: bool,
    spawn_mode: StreamSpawnMode,
    offer_drag_seq: u64,
    title: String,
    app_name: String,
    width: u32,
    height: u32,
    bitrate_kbps: u32,
    stream_key: [u8; 32],
}

enum StreamAsyncEvent {
    OutboundSocketReady {
        stream_id: u64,
        result: Result<TcpStream, String>,
    },
    InboundSocketReady {
        offer: Box<InboundOfferMeta>,
        result: Result<TcpStream, String>,
    },
    ViewerOpened {
        stream_id: u64,
        offer_drag_seq: u64,
        result: Result<Box<WindowStreamReceiverHandle>, String>,
    },
}

/// Present while Yest KVM is the one that extended onto the virtual monitor, so a crash or a
/// forced kill can be cleaned up on the next start.
fn vdd_marker_path() -> Option<PathBuf> {
    // Tests must not turn off the virtual monitor of the user.
    prefs_file_path()
        .filter(|_| !cfg!(test))
        .map(|p| p.with_file_name("vdd-extended.marker"))
}

fn vdd_marker_set() -> bool {
    vdd_marker_path().is_some_and(|p| p.exists())
}

fn set_vdd_marker(on: bool) {
    let Some(path) = vdd_marker_path() else {
        return;
    };
    let result = if on {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        std::fs::write(&path, b"extended by yestkvm")
    } else if path.exists() {
        std::fs::remove_file(&path)
    } else {
        Ok(())
    };
    if let Err(err) = result {
        tracing::warn!(%err, "could not update the virtual display marker");
    }
}

async fn detach_virtual_display_blocking() -> Result<(usize, usize), String> {
    let result = tokio::task::spawn_blocking(detach_virtual_display)
        .await
        .map_err(|e| format!("detach task failed: {e}"))?;
    if result.is_ok() {
        set_vdd_marker(false);
    }
    result
}

/// Detaches the virtual monitor only if Yest KVM attached it.
async fn release_virtual_display() {
    if vdd_marker_set() {
        match detach_virtual_display_blocking().await {
            Ok((moved, stuck)) => tracing::info!(moved, stuck, "virtual display detached"),
            Err(err) => tracing::warn!(%err, "virtual display detach failed"),
        }
    }
}

/// Adds the virtual monitor, where apps sent to the peer live. Nothing is shown on the peer until
/// an app is moved there.
async fn turn_on_virtual_display(state: &SharedState) -> Result<String, String> {
    let screen = {
        let guard = state.lock().expect("ipc snapshot mutex");
        if guard.cmd_tx.is_none() {
            return Err("Connect to the other PC first.".into());
        }
        if !guard.config.window_streaming_enabled {
            return Err("Turn on Window & display streaming on both PCs first.".into());
        }
        // As large as the peer's main monitor, so a maximized app fills it.
        guard
            .monitors
            .iter()
            .filter(|m| m.peer_id != guard.local_peer_id)
            .min_by_key(|m| (m.monitor.x != 0) || (m.monitor.y != 0))
            .map(|m| ViewingScreen {
                width: m.monitor.width.max(0) as u32,
                height: m.monitor.height.max(0) as u32,
                scale: m.monitor.dpi_scale.0,
            })
    };
    tokio::task::spawn_blocking(move || extend_virtual_display(screen))
        .await
        .map_err(|e| format!("extend task failed: {e}"))??;
    set_vdd_marker(true);
    Ok("Ready. Drag an app to the edge next to the other PC to use it there.".into())
}

/// What the PC showing a stream asks the sending PC for.
fn quality_message(stream_id: u64, quality: StreamQualityPreset) -> ControlMessage {
    ControlMessage::WindowStreamQuality {
        stream_id,
        max_height: quality.max_height(),
        fps: quality.max_fps(),
        bitrate_kbps: quality.bitrate_kbps(),
    }
}

/// Called when an app is sent to the peer. Without a virtual monitor the app would stay on this
/// screen too, and come to the front on every click in its stream.
fn turn_on_virtual_display_for_sent_app(state: &SharedState, coordinator: &SessionCoordinator) {
    if !coordinator.virtual_rects().is_empty()
        || std::mem::replace(
            &mut state
                .lock()
                .expect("ipc snapshot mutex")
                .virtual_monitor_starting,
            true,
        )
    {
        return;
    }
    let state = Arc::clone(state);
    tokio::spawn(async move {
        let installed = tokio::task::spawn_blocking(vdd_state)
            .await
            .is_ok_and(|s| matches!(s, VddState::Detached | VddState::DuplicatedOnPrimary));
        let error = if installed {
            turn_on_virtual_display(&state).await.err()
        } else {
            None
        };
        let connected = {
            let mut guard = state.lock().expect("ipc snapshot mutex");
            guard.virtual_monitor_starting = false;
            if let Some(err) = error {
                tracing::warn!(%err, "could not turn on the virtual monitor for a sent app");
                guard.last_error = Some(err);
            }
            guard.cmd_tx.is_some()
        };
        if !connected {
            release_virtual_display().await;
        }
        refresh_display_state(&state).await;
    });
}

/// Explicit Detach: bring the apps back first, then remove the monitor.
async fn stop_and_detach(state: &SharedState) -> Result<String, String> {
    let cmd_tx = {
        let mut guard = state.lock().expect("ipc snapshot mutex");
        guard.resume_extend_peer = None;
        guard.cmd_tx.clone()
    };
    let mut returned = 0;
    if let Some(tx) = cmd_tx {
        let (reply, done) = oneshot::channel();
        if tx
            .send(DaemonCommand::ReturnParkedWindows { reply })
            .await
            .is_ok()
        {
            returned = done.await.unwrap_or(0);
        }
    }
    let (moved, stuck) = detach_virtual_display_blocking().await?;
    let moved = moved + returned;
    Ok(if stuck > 0 {
        format!(
            "Virtual monitor detached. Moved {moved} window(s); {stuck} elevated window(s) were left to Windows."
        )
    } else {
        format!("Virtual monitor detached. Moved {moved} window(s) back.")
    })
}

/// Re-reads displays and the virtual monitor state, then updates the KVM monitor layout.
async fn refresh_display_state(state: &SharedState) -> (usize, VddState) {
    let (local, name) = {
        let guard = state.lock().expect("ipc snapshot mutex");
        (guard.local_peer_id, guard.config.display_name.clone())
    };
    let (outputs, vdd, monitors) = tokio::task::spawn_blocking(move || {
        let monitors = create_platform_window_mgr(local, &name).list_monitors();
        (probe_display_outputs(), vdd_state(), monitors.ok())
    })
    .await
    .unwrap_or_default();
    let count = outputs.len();
    let sessions = {
        let mut guard = state.lock().expect("ipc snapshot mutex");
        guard.vdd_state = vdd;
        guard.display_outputs.clone_from(&outputs);
        if guard.cmd_tx.is_none()
            && let Some(monitors) = &monitors
        {
            guard.monitors = monitors
                .iter()
                .filter(|m| !outputs.iter().any(|o| o.is_virtual && o.monitor_id == m.id))
                .map(|monitor| PeerMonitorItem {
                    peer_id: local,
                    monitor: monitor.clone(),
                })
                .collect();
        }
        guard.all_sessions()
    };
    if let Some(monitors) = monitors {
        for tx in sessions {
            let _ = tx
                .send(DaemonCommand::ResyncMonitors {
                    monitors: monitors.clone(),
                    outputs: outputs.clone(),
                })
                .await;
        }
    }
    (count, vdd)
}

async fn connect_video_socket(
    remote_ip: IpAddr,
    port: u16,
    stream_id: u64,
    auth_token: [u8; 32],
) -> Result<TcpStream, String> {
    let addr = SocketAddr::new(remote_ip, port);
    let mut stream = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(addr))
        .await
        .map_err(|_| format!("Timed out connecting video socket to {addr}"))?
        .map_err(|e| format!("Failed connecting video socket to {addr}: {e}"))?;
    let _ = stream.set_nodelay(true);
    let preamble = encode_video_preamble(stream_id, &auth_token);
    stream
        .write_all(&preamble)
        .await
        .map_err(|e| format!("Failed writing video preamble to {addr}: {e}"))?;
    Ok(stream)
}

async fn await_broker_socket(rx: oneshot::Receiver<TcpStream>) -> Result<TcpStream, String> {
    tokio::time::timeout(Duration::from_secs(6), rx)
        .await
        .map_err(|_| "Timed out waiting for peer to open video socket".to_string())?
        .map_err(|_| "Video stream broker cancelled before peer connected".to_string())
}

/// Tells the peer whether apps it streams here may come as HEVC. Asking the graphics card takes
/// too long for the session loop.
fn tell_video_codecs(session: Arc<HybridSession>, state: SharedState) {
    tokio::task::spawn_blocking(move || {
        let can = kvm_stream::decodes_hevc();
        let allowed = state.lock().is_ok_and(|s| s.config.options.hevc);
        let _ = session.send_control(ControlMessage::VideoCodecs {
            hevc: can && allowed,
        });
    });
}

struct ParkedWindow {
    came_from: Origin,
    since: Instant,
}

/// Where a window was before it went to the virtual monitor. Empty until it is there, and for one
/// that opened there by itself.
type Origin = Arc<OnceLock<kvm_stream::SavedPlacement>>;

/// A window on its way, and what happens when it has arrived.
enum Moving {
    /// To the virtual monitor. `then` streams it from there.
    Out { then: Option<StreamSpawnMode> },
    /// There again, because the app put itself back.
    Again,
    /// Back to this screen.
    Home { focus: bool },
}

/// The window, the number of the move and how it went.
type Moved = (WindowId, u64, Result<(), String>);

struct ActiveVideoStreams {
    next_id: u64,
    is_initiator: bool,
    remote_tcp_ip: IpAddr,
    enabled: bool,
    /// Another session is the main one, which is the only one that streams.
    with_another_pc: bool,
    preset: StreamQualityPreset,
    /// The peer shows HEVC, and what the option here says about using it.
    peer_shows_hevc: bool,
    hevc_allowed: bool,
    /// Both of them, followed by open streams.
    hevc: Arc<AtomicBool>,
    broker: Option<VideoStreamBroker>,
    listener_port: Option<u16>,
    pending_outbound: HashMap<u64, PendingOutboundOffer>,
    senders: HashMap<u64, WindowStreamSenderHandle>,
    outbound_extended_ids: HashSet<u64>,
    /// Outbound display streams: stream ID to monitor device path.
    display_paths: HashMap<u64, String>,
    /// Inbound extended-display viewers.
    inbound_extended_ids: HashSet<u64>,
    /// Windows sitting on the virtual monitor, each shown on the peer as its own window.
    parked: HashMap<WindowId, ParkedWindow>,
    /// Windows on their way there or back, with the number of the last move.
    moving: HashMap<WindowId, (u64, Moving)>,
    moves: u64,
    moved_tx: flume::Sender<Moved>,
    moved_rx: flume::Receiver<Moved>,
    /// Windows on the virtual monitor that must not be offered again until they leave it.
    not_offered: HashSet<WindowId>,
    /// Streamed apps Windows did not let us move, such as elevated ones.
    not_movable: HashSet<WindowId>,
    /// The app on the virtual monitor that was active at the last check.
    active_parked: Option<WindowId>,
    /// When a taskbar click on an app shown on the peer was last passed on.
    last_taskbar_toggle: Option<Instant>,
    receivers: HashMap<u64, WindowStreamReceiverHandle>,
    /// Streams whose viewer is being opened. One that is taken out meanwhile is closed again.
    opening: HashSet<u64>,
    /// Windows we asked the peer to stream here, and who waits for the answer.
    asked_for: HashMap<WindowId, oneshot::Sender<Result<(), String>>>,
    closing: Vec<std::thread::JoinHandle<()>>,
    /// Hash of the app icon each viewer shows.
    viewer_icons: HashMap<u64, [u8; 32]>,
    /// App size asked for by each viewer.
    viewer_scales: HashMap<u64, u32>,
    /// Scale the virtual monitor was given for the peer, and the task that is doing it.
    virtual_scale: Option<u32>,
    scaling: Option<tokio::task::JoinHandle<()>>,
    drag_released_seq: u64,
    async_tx: mpsc::Sender<StreamAsyncEvent>,
    async_rx: mpsc::Receiver<StreamAsyncEvent>,
    input_tx: flume::Sender<(u64, StreamInputEvent)>,
    input_rx: flume::Receiver<(u64, StreamInputEvent)>,
    request_tx: flume::Sender<ViewerRequest>,
    request_rx: flume::Receiver<ViewerRequest>,
    ended_tx: flume::Sender<(u64, String)>,
    ended_rx: flume::Receiver<(u64, String)>,
}

impl ActiveVideoStreams {
    fn new(
        is_initiator: bool,
        remote_tcp_ip: IpAddr,
        enabled: bool,
        preset: StreamQualityPreset,
        video: Option<(VideoStreamBroker, u16)>,
    ) -> Self {
        let (async_tx, async_rx) = mpsc::channel(16);
        let (input_tx, input_rx) = flume::unbounded();
        let (request_tx, request_rx) = flume::unbounded();
        let (ended_tx, ended_rx) = flume::unbounded();
        let (moved_tx, moved_rx) = flume::unbounded();
        let (broker, listener_port) = video.unzip();
        let seed_hi = u64::from(std::process::id()) << 32;
        Self {
            next_id: seed_hi | 1,
            is_initiator,
            remote_tcp_ip,
            enabled,
            with_another_pc: false,
            preset,
            peer_shows_hevc: false,
            hevc_allowed: true,
            hevc: Arc::default(),
            broker,
            listener_port,
            pending_outbound: HashMap::new(),
            senders: HashMap::new(),
            outbound_extended_ids: HashSet::new(),
            display_paths: HashMap::new(),
            inbound_extended_ids: HashSet::new(),
            parked: HashMap::new(),
            moving: HashMap::new(),
            moves: 0,
            moved_tx,
            moved_rx,
            not_offered: HashSet::new(),
            not_movable: HashSet::new(),
            active_parked: None,
            last_taskbar_toggle: None,
            receivers: HashMap::new(),
            opening: HashSet::new(),
            asked_for: HashMap::new(),
            closing: Vec::new(),
            viewer_icons: HashMap::new(),
            viewer_scales: HashMap::new(),
            virtual_scale: None,
            scaling: None,
            drag_released_seq: 0,
            async_tx,
            async_rx,
            input_tx,
            input_rx,
            request_tx,
            request_rx,
            ended_tx,
            ended_rx,
        }
    }

    fn allow_hevc(&mut self, allowed: bool) {
        self.hevc_allowed = allowed;
        self.choose_codec();
    }

    fn choose_codec(&self) {
        self.hevc
            .store(self.hevc_allowed && self.peer_shows_hevc, Ordering::Release);
    }

    fn is_target_active(&self, target: &StreamTarget) -> bool {
        self.pending_outbound.values().any(|p| &p.target == target)
            || match target {
                StreamTarget::Window(wid) => self
                    .senders
                    .values()
                    .any(|s| !s.stats().is_display && s.stats().window_id == *wid),
                StreamTarget::Display { .. } => self.senders.values().any(|s| s.stats().is_display),
            }
    }

    /// Screen-edge switching pauses while an extended display is streaming in either direction.
    fn has_extended_display(&self) -> bool {
        !self.outbound_extended_ids.is_empty()
            || self
                .inbound_extended_ids
                .iter()
                .any(|id| self.receivers.contains_key(id))
    }

    /// Closes a stream without holding up the session loop, which also moves the cursor between
    /// the PCs. Dropping a handle waits for its encoder, decoder and window to finish.
    fn close_in_background(&mut self, stream: impl Send + 'static) {
        self.closing.retain(|t| !t.is_finished());
        if let Ok(thread) = std::thread::Builder::new()
            .name("yestkvm-stream-close".into())
            .spawn(move || drop(stream))
        {
            self.closing.push(thread);
        }
    }

    /// Gives streams that are still closing a moment to finish before the session ends.
    async fn wait_until_closed(&mut self, limit: Duration) {
        let deadline = Instant::now() + limit;
        while self.closing.iter().any(|t| !t.is_finished()) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        self.closing.retain(|t| !t.is_finished());
    }

    /// Starts moving a window about to be shown on the peer onto the virtual monitor, off this
    /// screen. `then` streams it when it is there. Returns false when there is nothing to move:
    /// it is there already, or there is no virtual monitor and it is streamed from this screen.
    fn park(
        &mut self,
        window_id: WindowId,
        then: Option<StreamSpawnMode>,
        coordinator: &mut SessionCoordinator,
    ) -> bool {
        let Some(rect) = coordinator.virtual_rects().first().copied() else {
            return false;
        };
        if self.parked.contains_key(&window_id)
            && !self.moving.contains_key(&window_id)
            && kvm_stream::window_in_rects(window_id.0, &[rect]) == Some(true)
        {
            return false;
        }
        let sizes = coordinator.sent_sizes();
        let parked = self
            .parked
            .entry(window_id)
            .or_insert_with(|| ParkedWindow {
                came_from: Origin::default(),
                since: Instant::now(),
            });
        let came_from = Arc::clone(&parked.came_from);
        self.start_move(window_id, Moving::Out { then }, move || {
            // Its own size is the one to come back to.
            sizes.undo_now(window_id);
            let saved = kvm_stream::park_window(window_id.0, rect)?;
            // When moved again after the app slipped off, the first position is the real one.
            let _ = came_from.set(saved);
            Ok(())
        });
        true
    }

    fn start_move(
        &mut self,
        window_id: WindowId,
        what: Moving,
        job: impl FnOnce() -> Result<(), String> + Send + 'static,
    ) {
        self.moves += 1;
        let number = self.moves;
        self.moving.insert(window_id, (number, what));
        let moved = self.moved_tx.clone();
        in_background(move || {
            let _ = moved.send((window_id, number, job()));
        });
    }

    /// Goes on with a window that has arrived or could not be moved.
    fn handle_moved(
        &mut self,
        (window_id, number, result): Moved,
        coordinator: &mut SessionCoordinator,
        state: &SharedState,
    ) {
        // Otherwise it was sent somewhere else in the meantime.
        if self.moving.get(&window_id).map(|(n, _)| *n) != Some(number) {
            return;
        }
        let Some((_, what)) = self.moving.remove(&window_id) else {
            return;
        };
        match (what, result) {
            (Moving::Out { then }, result) => {
                match result {
                    Ok(()) => {
                        if let Some(parked) = self.parked.get_mut(&window_id) {
                            parked.since = Instant::now();
                        }
                        coordinator.refit_sent_windows();
                    }
                    Err(err) => {
                        tracing::warn!(%err, ?window_id, "window stays on this screen");
                        self.parked.remove(&window_id);
                        self.not_movable.insert(window_id);
                    }
                }
                if let Some(mode) = then {
                    self.stream_dragged(window_id, mode, coordinator, state);
                }
            }
            (Moving::Home { focus }, Ok(())) => {
                tracing::info!(?window_id, "app returned to this screen");
                if focus {
                    // Otherwise it comes back behind whatever else is open.
                    let _ = coordinator.switcher().focus_local(window_id, false);
                }
            }
            (Moving::Home { .. }, Err(err)) => {
                tracing::debug!(%err, ?window_id, "app not returned");
            }
            (Moving::Again, Ok(())) => {}
            (Moving::Again, Err(err)) => {
                tracing::debug!(%err, ?window_id, "app left the virtual monitor");
            }
        }
    }

    /// Streams an app that was dragged to the other PC.
    fn stream_dragged(
        &mut self,
        window_id: WindowId,
        mode: StreamSpawnMode,
        coordinator: &mut SessionCoordinator,
        state: &SharedState,
    ) {
        match self.start_outbound_window(window_id, mode, coordinator) {
            Ok(_) => turn_on_virtual_display_for_sent_app(state, coordinator),
            Err(err) => {
                tracing::debug!(%err, ?window_id, "drag-to-edge stream trigger skipped");
            }
        }
    }

    /// Starts moving an app back to this screen, and activates it there with `focus`.
    fn send_home(&mut self, window_id: WindowId, focus: bool) {
        let Some(parked) = self.parked.remove(&window_id) else {
            return;
        };
        // Skipped until it has left the virtual monitor, in case it cannot be moved.
        self.not_offered.insert(window_id);
        self.start_move(window_id, Moving::Home { focus }, move || {
            kvm_stream::unpark_window(window_id.0, parked.came_from.get().copied())
        });
    }

    fn stop_window(&mut self, window_id: WindowId, coordinator: &mut SessionCoordinator) {
        let target = StreamTarget::Window(window_id);
        let ids: Vec<u64> = self
            .pending_outbound
            .values()
            .filter(|p| p.target == target)
            .map(|p| p.stream_id)
            .chain(
                self.senders
                    .iter()
                    .filter(|(_, s)| !s.stats().is_display && s.stats().window_id == window_id)
                    .map(|(id, _)| *id),
            )
            .collect();
        for id in ids {
            let _ = self.stop_matching(Some(id), coordinator, true);
        }
    }

    /// Starts moving every app back to this screen. The answer says how many came back.
    fn return_parked_windows(
        &mut self,
        coordinator: &mut SessionCoordinator,
    ) -> oneshot::Receiver<usize> {
        let virtual_displays: Vec<u64> = self.display_paths.keys().copied().collect();
        for id in virtual_displays {
            let _ = self.stop_matching(Some(id), coordinator, true);
        }
        let ids: Vec<WindowId> = self.parked.keys().copied().collect();
        let returned = Arc::new(AtomicUsize::new(0));
        for id in ids {
            self.stop_window(id, coordinator);
            let Some(parked) = self.parked.remove(&id) else {
                continue;
            };
            self.not_offered.insert(id);
            let returned = Arc::clone(&returned);
            self.start_move(id, Moving::Home { focus: false }, move || {
                kvm_stream::unpark_window(id.0, parked.came_from.get().copied())?;
                returned.fetch_add(1, Ordering::Relaxed);
                Ok(())
            });
        }
        let (tx, rx) = oneshot::channel();
        in_background(move || {
            let _ = tx.send(returned.load(Ordering::Relaxed));
        });
        rx
    }

    /// Apps shown on the peer that are still on this screen, because the virtual monitor was not on
    /// yet when they were sent.
    fn sent_but_still_visible(&mut self) -> Vec<WindowId> {
        let sent: HashSet<WindowId> = self
            .senders
            .values()
            .map(|s| s.stats())
            .filter(|s| !s.is_display)
            .map(|s| s.window_id)
            .collect();
        self.not_movable.retain(|id| sent.contains(id));
        sent.into_iter()
            .filter(|id| !self.parked.contains_key(id) && !self.not_movable.contains(id))
            .collect()
    }

    /// Keeps apps on the virtual monitor and their windows on the peer in step: an app that shows
    /// up there is streamed, one that leaves is not, and one whose stream ended (closed on the
    /// peer, refused, failed) comes back to this screen.
    fn sync_parked_windows(&mut self, coordinator: &mut SessionCoordinator) {
        const SETTLE: Duration = Duration::from_secs(2);
        let rects = coordinator.virtual_rects().to_vec();
        if rects.is_empty() && self.parked.is_empty() {
            return;
        }
        let dragging = coordinator.switcher().any_mouse_button_held();
        let parked: Vec<(WindowId, Instant)> =
            self.parked.iter().map(|(id, p)| (*id, p.since)).collect();
        for (id, since) in parked {
            if self.moving.contains_key(&id) {
                continue;
            }
            if !self.is_target_active(&StreamTarget::Window(id)) {
                self.send_home(id, true);
            } else if !dragging && kvm_stream::window_in_rects(id.0, &rects) == Some(false) {
                if since.elapsed() < SETTLE {
                    // The app was still handling the drag and put itself back under the cursor.
                    if let Some(rect) = rects.first().copied() {
                        self.start_move(id, Moving::Again, move || {
                            kvm_stream::park_window(id.0, rect).map(|_| ())
                        });
                    }
                } else {
                    self.stop_window(id, coordinator);
                    self.parked.remove(&id);
                }
            }
        }
        if !dragging && !rects.is_empty() {
            for id in self.sent_but_still_visible() {
                self.park(id, None, coordinator);
            }
        }
        self.not_offered
            .retain(|id| kvm_stream::window_in_rects(id.0, &rects) == Some(true));
        if !self.enabled || dragging || !self.display_paths.is_empty() {
            return;
        }
        for id in coordinator.switcher().local_window_ids() {
            if self.parked.contains_key(&id)
                || self.moving.contains_key(&id)
                || self.not_offered.contains(&id)
                || self.is_target_active(&StreamTarget::Window(id))
                || kvm_stream::window_in_rects(id.0, &rects) != Some(true)
            {
                continue;
            }
            self.parked.insert(
                id,
                ParkedWindow {
                    came_from: Origin::default(),
                    since: Instant::now(),
                },
            );
            if let Err(err) =
                self.start_outbound_window(id, StreamSpawnMode::NormalWindow, coordinator)
            {
                tracing::debug!(%err, window_id = ?id, "app on the virtual monitor not streamed");
                self.send_home(id, false);
            }
        }
    }

    /// Tells the peer how large its apps should look here: as the user has set it, or like
    /// everything else on the screen their window is on.
    fn sync_viewer_scales(&mut self, coordinator: &SessionCoordinator) {
        self.viewer_scales
            .retain(|id, _| self.receivers.contains_key(id));
        for (id, receiver) in &self.receivers {
            let Some(window) = receiver
                .viewer_window()
                .filter(|_| !receiver.stats().is_display)
            else {
                continue;
            };
            let Some(percent) = coordinator
                .options()
                .app_size
                .or_else(|| kvm_stream::window_scale(window.0))
            else {
                continue;
            };
            if self.viewer_scales.insert(*id, percent) != Some(percent) {
                coordinator.send_stream_input(*id, StreamInputEvent::Scale { percent });
            }
        }
    }

    /// Gives the virtual monitor the scale the peer asked for.
    fn sync_virtual_scale(&mut self, coordinator: &SessionCoordinator) {
        // Apps follow the new scale on their own time and change their size with it.
        const SETTLE: Duration = Duration::from_millis(700);
        if coordinator.virtual_rects().is_empty() {
            self.virtual_scale = None;
            return;
        }
        if let Some(task) = self.scaling.take_if(|t| t.is_finished()) {
            drop(task);
            coordinator.refit_sent_windows();
        }
        if self.scaling.is_some() || coordinator.app_scale() == self.virtual_scale {
            return;
        }
        self.virtual_scale = coordinator.app_scale();
        if let Some(percent) = self.virtual_scale {
            self.scaling = Some(tokio::task::spawn_blocking(move || {
                match kvm_stream::scale_virtual_display(percent) {
                    Ok(got) => tracing::info!(percent, got, "scale of the virtual monitor"),
                    Err(err) => tracing::warn!(%err, "apps keep their own scale"),
                }
                std::thread::sleep(SETTLE);
            }));
        }
    }

    /// A click on the taskbar button of an app shown on the peer works on its window there, since
    /// nothing of it can be seen here. Windows activates the app on the first click and minimizes
    /// it on the next, so both count; the app itself is shown again to keep it streaming.
    fn follow_sent_app_picked_here(&mut self, coordinator: &mut SessionCoordinator) {
        const SETTLE: Duration = Duration::from_secs(2);
        const PEER_INPUT: Duration = Duration::from_millis(1500);
        const ONE_CLICK: Duration = Duration::from_secs(1);
        let active = self
            .parked
            .keys()
            .copied()
            .find(|id| coordinator.switcher().is_foreground_window(*id));
        let newly_active = active.filter(|id| self.active_parked != Some(*id));
        self.active_parked = active;
        // Right after a move the app is still active from the drag.
        let settled: Vec<WindowId> = self
            .parked
            .iter()
            .filter(|(_, p)| p.since.elapsed() >= SETTLE)
            .map(|(id, _)| *id)
            .collect();
        let newly_active = newly_active.filter(|id| settled.contains(id));
        // Activating or minimizing it from the peer's window is not a click made here.
        if coordinator.peer_used_sent_app_within(PEER_INPUT) || coordinator.is_forwarding_active() {
            return;
        }
        let minimized = settled
            .iter()
            .copied()
            .find(|id| kvm_stream::is_minimized(id.0));
        let Some(picked) = taskbar_click(
            minimized,
            newly_active,
            kvm_stream::cursor_on_taskbar(),
            self.last_taskbar_toggle
                .is_some_and(|t| t.elapsed() < ONE_CLICK),
        ) else {
            return;
        };
        self.last_taskbar_toggle = Some(Instant::now());
        // Keep it streaming.
        kvm_stream::unminimize_window(picked.0);
        let stream_id = self.senders.iter().find_map(|(stream_id, s)| {
            let stats = s.stats();
            (!stats.is_display && stats.window_id == picked).then_some(*stream_id)
        });
        if let Some(stream_id) = stream_id {
            coordinator.toggle_sent_app_on_peer(stream_id);
        }
    }

    /// Uses the quality the viewing PC asked for on one of our outbound streams.
    fn apply_viewer_quality(&mut self, stream_id: u64, quality: StreamQualityPreset) -> bool {
        if let Some(sender) = self.senders.get(&stream_id) {
            sender.set_quality(quality);
            true
        } else if let Some(pending) = self.pending_outbound.get_mut(&stream_id) {
            pending.preset = quality;
            true
        } else {
            false
        }
    }

    /// Tells the PCs sending us streams about a quality change made here.
    fn send_quality_to_senders(&self, coordinator: &SessionCoordinator) {
        for stream_id in self.receivers.keys() {
            let _ = coordinator.send_control_message(quality_message(*stream_id, self.preset));
        }
    }

    /// Local viewer windows and the peer window each one shows.
    fn viewer_windows(&self) -> HashMap<WindowId, WindowId> {
        self.receivers
            .values()
            .filter_map(|r| {
                let stats = r.stats();
                (!stats.is_display)
                    .then(|| r.viewer_window())
                    .flatten()
                    .map(|viewer| (viewer, stats.window_id))
            })
            .collect()
    }

    /// Puts the streamed app's icon on its viewer once the peer has sent it.
    fn sync_viewer_icons(&mut self, coordinator: &SessionCoordinator) {
        self.viewer_icons
            .retain(|id, _| self.receivers.contains_key(id));
        for (id, receiver) in &self.receivers {
            let stats = receiver.stats();
            if stats.is_display || receiver.viewer_window().is_none() {
                continue;
            }
            let Some((hash, width, height, rgba)) = coordinator.peer_window_icon(stats.window_id)
            else {
                continue;
            };
            if self.viewer_icons.get(id) == Some(&hash) {
                continue;
            }
            self.viewer_icons.insert(*id, hash);
            if let Some((taskbar, title)) = crate::app_badge::stream_icons(width, height, &rgba) {
                receiver.set_icons(taskbar, title);
            }
        }
    }

    /// Closes a viewer that was dragged back; the PC that owns the app then shows it again.
    fn return_viewer(&mut self, viewer: WindowId, coordinator: &mut SessionCoordinator) {
        let id = self
            .receivers
            .iter()
            .find(|(_, r)| r.viewer_window() == Some(viewer))
            .map(|(id, _)| *id);
        if let Some(id) = id {
            let _ = self.stop_matching(Some(id), coordinator, true);
        }
    }

    fn virtual_stream_id(&self, device_path: &str) -> Option<u64> {
        self.display_paths
            .iter()
            .find(|(_, path)| path.as_str() == device_path)
            .map(|(id, _)| *id)
            .or_else(|| {
                self.pending_outbound
                    .values()
                    .find(|p| p.display_path.as_deref() == Some(device_path))
                    .map(|p| p.stream_id)
            })
    }

    /// Re-reads monitor rectangles so input keeps landing correctly after a layout change.
    fn refresh_display_rects(
        &mut self,
        outputs: &[DisplayOutputInfo],
        coordinator: &mut SessionCoordinator,
    ) {
        for (stream_id, path) in &self.display_paths {
            if let Some(o) = outputs.iter().find(|o| &o.device_path == path) {
                coordinator.register_outbound_stream(
                    *stream_id,
                    StreamTarget::Display {
                        monitor_id: o.monitor_id.clone(),
                        rect_x: o.x,
                        rect_y: o.y,
                        rect_w: o.width,
                        rect_h: o.height,
                    },
                );
            }
        }
    }

    fn exit_all_viewer_fullscreen(&self) {
        for r in self.receivers.values() {
            r.exit_fullscreen();
        }
    }

    fn finish_all_drag_follows(&mut self) {
        self.drag_released_seq = self.drag_released_seq.saturating_add(1);
        for r in self.receivers.values() {
            r.finish_drag_follow();
        }
    }

    fn ipc_items(&self) -> Vec<ActiveStreamIpcItem> {
        let mut out = Vec::with_capacity(self.senders.len() + self.receivers.len());
        for s in self.senders.values() {
            let st = s.stats();
            out.push(ActiveStreamIpcItem {
                stream_id: st.stream_id,
                window_id: st.window_id,
                title: st.title,
                app_name: st.app_name,
                outbound: st.outbound,
                width: st.width,
                height: st.height,
                fps: st.fps,
                codec_name: st.codec_name,
                game_mouse_locked: st.game_mouse_locked,
                is_display: st.is_display,
            });
        }
        for r in self.receivers.values() {
            let st = r.stats();
            out.push(ActiveStreamIpcItem {
                stream_id: st.stream_id,
                window_id: st.window_id,
                title: st.title,
                app_name: st.app_name,
                outbound: st.outbound,
                width: st.width,
                height: st.height,
                fps: st.fps,
                codec_name: st.codec_name,
                game_mouse_locked: st.game_mouse_locked,
                is_display: st.is_display,
            });
        }
        out.sort_by_key(|i| i.stream_id);
        out
    }

    /// Asks the peer to stream its window `window_id` here. `reply` gets the peer's answer.
    fn ask_for_window(
        &mut self,
        window_id: WindowId,
        reply: oneshot::Sender<Result<(), String>>,
        coordinator: &SessionCoordinator,
    ) {
        let refused = if !self.enabled {
            Some("Streaming is off. Turn it on in Settings first.".to_string())
        } else if self
            .receivers
            .values()
            .map(WindowStreamReceiverHandle::stats)
            .any(|s| !s.is_display && s.window_id == window_id)
        {
            Some("That app is already open on this PC.".into())
        } else if self.receivers.len() + self.opening.len() >= 4 {
            Some("At most 4 apps can be open here at once. Close one first.".into())
        } else {
            coordinator
                .send_control_message(ControlMessage::WindowStreamRequest { window_id })
                .err()
        };
        match refused {
            Some(err) => {
                let _ = reply.send(Err(err));
            }
            None => {
                self.asked_for.insert(window_id, reply);
            }
        }
    }

    /// The peer wants to use our window `window_id` on its side.
    fn send_window_on_request(
        &mut self,
        window_id: WindowId,
        coordinator: &mut SessionCoordinator,
    ) -> Result<(), String> {
        if !self.enabled {
            return Err(if self.with_another_pc {
                "The other PC streams with another PC right now, and can do that with one only."
                    .into()
            } else {
                "Streaming is off on the other PC. Turn it on in Settings there.".into()
            });
        }
        let _ = coordinator.switcher_mut().refresh_local_windows();
        if coordinator
            .switcher()
            .find_local_window(window_id)
            .is_some()
        {
            // A minimized window has nothing to capture. Leaves the active window alone.
            kvm_stream::unminimize_window(window_id.0);
        }
        self.start_outbound_window(window_id, StreamSpawnMode::NormalWindow, coordinator)
            .map(|_| ())
    }

    fn start_outbound_window(
        &mut self,
        window_id: WindowId,
        spawn_mode: StreamSpawnMode,
        coordinator: &mut SessionCoordinator,
    ) -> Result<u64, String> {
        let info = coordinator
            .switcher()
            .find_local_window(window_id)
            .or_else(|| {
                let _ = coordinator.switcher_mut().refresh_local_windows();
                coordinator.switcher().find_local_window(window_id)
            })
            .ok_or_else(|| "Selected window was closed or is no longer available.".to_string())?;
        if is_own_window(&info.app_name, &info.title) {
            return Err("Skipping self Yest KVM control window.".into());
        }
        if coordinator
            .switcher()
            .viewer_sources()
            .contains_key(&window_id)
        {
            return Err("That window already runs on the other PC.".into());
        }
        let (src_w, src_h) = coordinator
            .switcher()
            .window_capture_rect(window_id)
            .or_else(|| coordinator.switcher().window_client_rect(window_id))
            .map(|(_, _, w, h)| (w.max(64) as u32, h.max(64) as u32))
            .unwrap_or((1280, 720));
        self.start_outbound_target(
            StreamTarget::Window(window_id),
            window_id,
            spawn_mode,
            false,
            info.title,
            info.app_name,
            src_w,
            src_h,
            coordinator,
        )
    }

    fn start_outbound_display(
        &mut self,
        monitor_id: String,
        coordinator: &mut SessionCoordinator,
    ) -> Result<u64, String> {
        let outputs = probe_display_outputs();
        let chosen = if monitor_id.trim().is_empty() {
            outputs
                .iter()
                .find(|o| o.is_virtual)
                .or_else(|| outputs.iter().find(|o| !o.is_primary))
                .or_else(|| outputs.first())
        } else {
            outputs
                .iter()
                .find(|o| o.monitor_id.eq_ignore_ascii_case(monitor_id.trim()))
        }
        .cloned()
        .ok_or_else(|| format!("Display output '{monitor_id}' not found."))?;

        let is_extended_display = outputs.len() > 1 && (chosen.is_virtual || !chosen.is_primary);
        if chosen.is_virtual
            && let Some(id) = self.virtual_stream_id(&chosen.device_path)
        {
            return Ok(id);
        }
        let virtual_path = (chosen.is_virtual).then(|| chosen.device_path.clone());
        let spawn_mode = if is_extended_display {
            StreamSpawnMode::BorderlessFullscreen
        } else {
            StreamSpawnMode::NormalWindow
        };
        let label = if is_extended_display {
            format!("Display {}", chosen.monitor_id)
        } else {
            format!("Mirror {}", chosen.monitor_id)
        };
        let target = StreamTarget::Display {
            monitor_id: chosen.monitor_id,
            rect_x: chosen.x,
            rect_y: chosen.y,
            rect_w: chosen.width,
            rect_h: chosen.height,
        };
        let stream_id = self.start_outbound_target(
            target,
            WindowId(0),
            spawn_mode,
            is_extended_display,
            label,
            chosen.adapter_name,
            chosen.width.max(64) as u32,
            chosen.height.max(64) as u32,
            coordinator,
        )?;
        if let Some(pending) = self.pending_outbound.get_mut(&stream_id) {
            // Only the virtual monitor has a path here: it is the one detached automatically.
            pending.display_path = virtual_path;
        }
        Ok(stream_id)
    }

    #[allow(clippy::too_many_arguments)]
    fn start_outbound_target(
        &mut self,
        target: StreamTarget,
        window_id: WindowId,
        spawn_mode: StreamSpawnMode,
        is_extended_virtual: bool,
        title: String,
        app_name: String,
        src_w: u32,
        src_h: u32,
        coordinator: &mut SessionCoordinator,
    ) -> Result<u64, String> {
        if !self.enabled {
            return Err("Window & display streaming is disabled.".into());
        }
        if self.is_target_active(&target) {
            return Err("That window or display is already streaming.".into());
        }
        if self.senders.len() + self.pending_outbound.len() >= 4 {
            return Err("Maximum of 4 simultaneous outbound streams reached.".into());
        }
        let (max_w, max_h) = self.preset.max_dimensions();
        let (enc_w, enc_h) = align_and_clamp_dimensions(src_w, src_h, max_w, max_h);
        let stream_key = generate_stream_key()?;
        let stream_id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let auth_token = derive_stream_auth_token(&stream_key, stream_id);

        let (connect_port, broker_registered) = if !self.is_initiator
            && let (Some(broker), Some(port)) = (&self.broker, self.listener_port)
        {
            let rx = broker.register(stream_id, auth_token);
            let async_tx = self.async_tx.clone();
            tokio::spawn(async move {
                let result = await_broker_socket(rx).await;
                let _ = async_tx
                    .send(StreamAsyncEvent::OutboundSocketReady { stream_id, result })
                    .await;
            });
            (Some(port), true)
        } else {
            (None, false)
        };

        self.pending_outbound.insert(
            stream_id,
            PendingOutboundOffer {
                stream_id,
                target: target.clone(),
                is_extended_virtual,
                display_path: None,
                title: title.clone(),
                app_name: app_name.clone(),
                enc_w,
                enc_h,
                preset: self.preset,
                stream_key,
                auth_token,
                broker_registered,
                answered: false,
                pending_socket: None,
            },
        );

        if let Err(err) = coordinator.send_control_message(ControlMessage::WindowStreamOffer {
            stream_id,
            window_id,
            target,
            spawn_mode,
            title,
            app_name,
            width: enc_w,
            height: enc_h,
            fps: self.preset.max_fps(),
            bitrate_kbps: self.preset.bitrate_kbps(),
            stream_key,
            connect_port,
        }) {
            if let Some(pending) = self.pending_outbound.remove(&stream_id)
                && pending.broker_registered
                && let Some(broker) = &self.broker
            {
                broker.cancel(stream_id);
            }
            return Err(err);
        }
        Ok(stream_id)
    }

    fn activate_outbound(
        &mut self,
        pending: PendingOutboundOffer,
        tcp_stream: TcpStream,
        coordinator: &mut SessionCoordinator,
    ) -> Result<(), String> {
        let handle = WindowStreamSenderHandle::start(
            pending.stream_id,
            pending.target.clone(),
            pending.title,
            pending.app_name,
            pending.enc_w,
            pending.enc_h,
            pending.preset,
            Arc::clone(&self.hevc),
            pending.stream_key,
            tcp_stream,
            Some(self.ended_tx.clone()),
        )?;
        coordinator.register_outbound_stream(pending.stream_id, pending.target);
        if let Some(path) = pending.display_path {
            self.display_paths.insert(pending.stream_id, path);
        }
        if pending.is_extended_virtual {
            self.outbound_extended_ids.insert(pending.stream_id);
        }
        self.senders.insert(pending.stream_id, handle);
        coordinator.set_extended_display_active(self.has_extended_display());
        Ok(())
    }

    fn handle_control(
        &mut self,
        msg: ControlMessage,
        coordinator: &mut SessionCoordinator,
        ipc_state: &SharedState,
    ) {
        match msg {
            ControlMessage::VideoCodecs { hevc } => {
                self.peer_shows_hevc = hevc;
                self.choose_codec();
            }
            ControlMessage::WindowStreamOffer {
                stream_id,
                window_id,
                target,
                spawn_mode,
                title,
                app_name,
                width,
                height,
                fps: _,
                bitrate_kbps,
                stream_key,
                connect_port,
            } => {
                if let Some(reply) = self.asked_for.remove(&window_id) {
                    let _ = reply.send(Ok(()));
                }
                if !self.enabled {
                    let _ = coordinator.send_control_message(ControlMessage::WindowStreamAnswer {
                        stream_id,
                        accepted: false,
                        reason: Some("Window & display streaming is disabled on target PC.".into()),
                        connect_port: None,
                    });
                    return;
                }
                if self.receivers.len() + self.opening.len() >= 4 {
                    let _ = coordinator.send_control_message(ControlMessage::WindowStreamAnswer {
                        stream_id,
                        accepted: false,
                        reason: Some("Target PC reached maximum active stream viewers.".into()),
                        connect_port: None,
                    });
                    return;
                }
                let auth_token = derive_stream_auth_token(&stream_key, stream_id);
                let meta = Box::new(InboundOfferMeta {
                    stream_id,
                    window_id,
                    is_display: matches!(target, StreamTarget::Display { .. }),
                    spawn_mode,
                    offer_drag_seq: self.drag_released_seq,
                    title,
                    app_name,
                    width,
                    height,
                    bitrate_kbps,
                    stream_key,
                });

                if let Some(port) = connect_port {
                    let _ = coordinator.send_control_message(ControlMessage::WindowStreamAnswer {
                        stream_id,
                        accepted: true,
                        reason: None,
                        connect_port: None,
                    });
                    let _ =
                        coordinator.send_control_message(quality_message(stream_id, self.preset));
                    let remote_ip = self.remote_tcp_ip;
                    let async_tx = self.async_tx.clone();
                    tokio::spawn(async move {
                        let result =
                            connect_video_socket(remote_ip, port, stream_id, auth_token).await;
                        let _ = async_tx
                            .send(StreamAsyncEvent::InboundSocketReady {
                                offer: meta,
                                result,
                            })
                            .await;
                    });
                } else if let (Some(broker), Some(port)) = (&self.broker, self.listener_port) {
                    let rx = broker.register(stream_id, auth_token);
                    let async_tx = self.async_tx.clone();
                    tokio::spawn(async move {
                        let result = await_broker_socket(rx).await;
                        let _ = async_tx
                            .send(StreamAsyncEvent::InboundSocketReady {
                                offer: meta,
                                result,
                            })
                            .await;
                    });
                    let _ = coordinator.send_control_message(ControlMessage::WindowStreamAnswer {
                        stream_id,
                        accepted: true,
                        reason: None,
                        connect_port: Some(port),
                    });
                    let _ =
                        coordinator.send_control_message(quality_message(stream_id, self.preset));
                } else {
                    let _ = coordinator.send_control_message(ControlMessage::WindowStreamAnswer {
                        stream_id,
                        accepted: false,
                        reason: Some(
                            "Target PC is not listening for multiplexed video sockets.".into(),
                        ),
                        connect_port: None,
                    });
                }
            }
            ControlMessage::WindowStreamQuality {
                stream_id,
                max_height,
                fps,
                bitrate_kbps,
            } => {
                let quality = StreamQualityPreset::custom(max_height, u32::from(fps), bitrate_kbps);
                if !self.apply_viewer_quality(stream_id, quality) {
                    tracing::debug!(stream_id, "quality for a stream that is not ours");
                }
            }
            ControlMessage::WindowStreamAnswer {
                stream_id,
                accepted,
                reason,
                connect_port,
            } => {
                if !accepted {
                    let msg = reason.unwrap_or_else(|| "Peer declined window stream offer.".into());
                    if let Some(pending) = self.pending_outbound.remove(&stream_id)
                        && pending.broker_registered
                        && let Some(broker) = &self.broker
                    {
                        broker.cancel(stream_id);
                    }
                    tracing::warn!(stream_id, %msg, "outbound window stream rejected");
                    if let Ok(mut guard) = ipc_state.lock() {
                        guard.last_error = Some(msg);
                    }
                    return;
                }
                let Some(mut pending) = self.pending_outbound.remove(&stream_id) else {
                    return;
                };
                pending.answered = true;
                if let Some(port) = connect_port {
                    let remote_ip = self.remote_tcp_ip;
                    let auth_token = pending.auth_token;
                    let async_tx = self.async_tx.clone();
                    self.pending_outbound.insert(stream_id, pending);
                    tokio::spawn(async move {
                        let result =
                            connect_video_socket(remote_ip, port, stream_id, auth_token).await;
                        let _ = async_tx
                            .send(StreamAsyncEvent::OutboundSocketReady { stream_id, result })
                            .await;
                    });
                } else if let Some(sock) = pending.pending_socket.take() {
                    if let Err(err) = self.activate_outbound(pending, sock, coordinator) {
                        tracing::error!(stream_id, %err, "failed starting outbound window stream");
                        let _ =
                            coordinator.send_control_message(ControlMessage::WindowStreamStop {
                                stream_id,
                                reason: Some(err.clone()),
                            });
                        if let Ok(mut guard) = ipc_state.lock() {
                            guard.last_error = Some(err);
                        }
                    }
                } else {
                    self.pending_outbound.insert(stream_id, pending);
                }
            }
            ControlMessage::WindowStreamStop { stream_id, reason } => {
                if let Some(why) = &reason {
                    tracing::info!(stream_id, %why, "peer stopped window stream");
                }
                if let Some(pending) = self.pending_outbound.remove(&stream_id)
                    && pending.broker_registered
                    && let Some(broker) = &self.broker
                {
                    broker.cancel(stream_id);
                }
                if let Some(s) = self.senders.remove(&stream_id) {
                    self.close_in_background(s);
                    self.outbound_extended_ids.remove(&stream_id);
                    self.display_paths.remove(&stream_id);
                    coordinator.unregister_outbound_stream(stream_id);
                }
                self.opening.remove(&stream_id);
                if let Some(r) = self.receivers.remove(&stream_id) {
                    self.close_in_background(r);
                }
                coordinator.set_extended_display_active(self.has_extended_display());
            }
            ControlMessage::WindowStreamKeyframeReq { stream_id } => {
                if let Some(sender) = self.senders.get(&stream_id) {
                    sender.request_keyframe();
                }
            }
            ControlMessage::WindowStreamCursor { stream_id, cursor } => {
                if let Some(receiver) = self.receivers.get(&stream_id) {
                    receiver.set_cursor(cursor);
                }
            }
            ControlMessage::WindowStreamRequest { window_id } => {
                match self.send_window_on_request(window_id, coordinator) {
                    Ok(()) => turn_on_virtual_display_for_sent_app(ipc_state, coordinator),
                    Err(reason) => {
                        tracing::info!(%reason, ?window_id, "app asked for by the peer not sent");
                        let _ = coordinator.send_control_message(
                            ControlMessage::WindowStreamDeclined { window_id, reason },
                        );
                    }
                }
            }
            ControlMessage::WindowStreamDeclined { window_id, reason } => {
                if let Some(reply) = self.asked_for.remove(&window_id) {
                    let _ = reply.send(Err(reason));
                }
            }
            ControlMessage::WindowStreamToggle { stream_id } => {
                if let Some(viewer) = self
                    .receivers
                    .get(&stream_id)
                    .and_then(WindowStreamReceiverHandle::viewer_window)
                {
                    let in_front = coordinator.switcher().is_foreground_window(viewer)
                        && !kvm_stream::is_minimized(viewer.0);
                    if in_front {
                        kvm_stream::minimize_window(viewer.0);
                    } else {
                        let _ = coordinator.switcher().focus_local(viewer, false);
                    }
                }
            }
            _ => {}
        }
    }

    fn handle_async(
        &mut self,
        ev: StreamAsyncEvent,
        coordinator: &mut SessionCoordinator,
        ipc_state: &SharedState,
    ) {
        match ev {
            StreamAsyncEvent::OutboundSocketReady { stream_id, result } => {
                let Some(mut pending) = self.pending_outbound.remove(&stream_id) else {
                    return;
                };
                match result {
                    Ok(sock) => {
                        if pending.answered {
                            if let Err(err) = self.activate_outbound(pending, sock, coordinator) {
                                tracing::error!(stream_id, %err, "failed starting outbound stream");
                                let _ = coordinator.send_control_message(
                                    ControlMessage::WindowStreamStop {
                                        stream_id,
                                        reason: Some(err.clone()),
                                    },
                                );
                                if let Ok(mut guard) = ipc_state.lock() {
                                    guard.last_error = Some(err);
                                }
                            }
                        } else {
                            pending.pending_socket = Some(sock);
                            self.pending_outbound.insert(stream_id, pending);
                        }
                    }
                    Err(err) => {
                        tracing::warn!(stream_id, %err, "outbound video socket failed");
                        let _ =
                            coordinator.send_control_message(ControlMessage::WindowStreamStop {
                                stream_id,
                                reason: Some(err.clone()),
                            });
                        if let Ok(mut guard) = ipc_state.lock() {
                            guard.last_error = Some(err);
                        }
                    }
                }
            }
            StreamAsyncEvent::InboundSocketReady { offer, result } => match result {
                Ok(sock) => {
                    let sid = offer.stream_id;
                    if offer.is_display
                        && matches!(offer.spawn_mode, StreamSpawnMode::BorderlessFullscreen)
                    {
                        self.inbound_extended_ids.insert(sid);
                    }
                    self.opening.insert(sid);
                    let requests = self.request_tx.clone();
                    let ended = self.ended_tx.clone();
                    let async_tx = self.async_tx.clone();
                    // Opening a window and a decoder takes a fifth of a second.
                    tokio::task::spawn_blocking(move || {
                        let offer_drag_seq = offer.offer_drag_seq;
                        let result = WindowStreamReceiverHandle::start(
                            sid,
                            offer.window_id,
                            offer.is_display,
                            offer.spawn_mode,
                            offer.title,
                            offer.app_name,
                            offer.width,
                            offer.height,
                            offer.bitrate_kbps,
                            offer.stream_key,
                            sock,
                            Some(requests),
                            Some(ended),
                        );
                        let _ = async_tx.blocking_send(StreamAsyncEvent::ViewerOpened {
                            stream_id: sid,
                            offer_drag_seq,
                            result: result.map(Box::new),
                        });
                    });
                }
                Err(err) => {
                    tracing::warn!(stream_id = offer.stream_id, %err, "inbound video socket failed");
                    let _ = coordinator.send_control_message(ControlMessage::WindowStreamStop {
                        stream_id: offer.stream_id,
                        reason: Some(err.clone()),
                    });
                    if let Ok(mut guard) = ipc_state.lock() {
                        guard.last_error = Some(err);
                    }
                }
            },
            StreamAsyncEvent::ViewerOpened {
                stream_id: sid,
                offer_drag_seq,
                result,
            } => {
                let wanted = self.opening.remove(&sid);
                match result {
                    Ok(receiver) if !wanted => self.close_in_background(receiver),
                    Ok(receiver) => {
                        let missed_drag_release = self.drag_released_seq > offer_drag_seq;
                        if missed_drag_release || !coordinator.is_drag_held() {
                            receiver.finish_drag_follow();
                        }
                        if let Some(rx) = receiver.take_input_receiver() {
                            let input_tx = self.input_tx.clone();
                            std::thread::Builder::new()
                                .name(format!("yestkvm-stream-inp-{sid}"))
                                .spawn(move || {
                                    while let Ok(ev) = rx.recv() {
                                        if input_tx.send((sid, ev)).is_err() {
                                            break;
                                        }
                                    }
                                })
                                .ok();
                        }
                        self.receivers.insert(sid, *receiver);
                        coordinator.set_extended_display_active(self.has_extended_display());
                    }
                    Err(_) if !wanted => {}
                    Err(err) => {
                        tracing::error!(sid, %err, "failed starting inbound DXGI stream viewer");
                        let _ =
                            coordinator.send_control_message(ControlMessage::WindowStreamStop {
                                stream_id: sid,
                                reason: Some(err.clone()),
                            });
                        if let Ok(mut guard) = ipc_state.lock() {
                            guard.last_error = Some(err);
                        }
                    }
                }
            }
        }
    }

    fn handle_ended(
        &mut self,
        stream_id: u64,
        reason: String,
        coordinator: &mut SessionCoordinator,
        ipc_state: &SharedState,
    ) {
        let mut stopped_any = false;
        if let Some(s) = self.senders.remove(&stream_id) {
            if s.stats().frames_processed == 0 {
                tracing::error!(stream_id, %reason, "failed starting outbound stream");
                if let Ok(mut guard) = ipc_state.lock() {
                    guard.last_error = Some(reason.clone());
                }
            }
            self.close_in_background(s);
            self.outbound_extended_ids.remove(&stream_id);
            self.display_paths.remove(&stream_id);
            coordinator.unregister_outbound_stream(stream_id);
            stopped_any = true;
        }
        if let Some(r) = self.receivers.remove(&stream_id) {
            self.close_in_background(r);
            stopped_any = true;
        }
        stopped_any |= self.opening.remove(&stream_id);
        if stopped_any {
            coordinator.set_extended_display_active(self.has_extended_display());
            tracing::info!(stream_id, %reason, "window stream ended; notifying peer");
            let _ = coordinator.send_control_message(ControlMessage::WindowStreamStop {
                stream_id,
                reason: Some(reason),
            });
        }
    }

    fn stop_matching(
        &mut self,
        target: Option<u64>,
        coordinator: &mut SessionCoordinator,
        notify_peer: bool,
    ) -> usize {
        let mut count = 0usize;
        let pending_ids: Vec<u64> = self
            .pending_outbound
            .keys()
            .copied()
            .filter(|id| target.is_none_or(|t| t == *id))
            .collect();
        for id in pending_ids {
            if let Some(p) = self.pending_outbound.remove(&id) {
                if p.broker_registered
                    && let Some(broker) = &self.broker
                {
                    broker.cancel(id);
                }
                if notify_peer {
                    let _ = coordinator.send_control_message(ControlMessage::WindowStreamStop {
                        stream_id: id,
                        reason: Some("Stopped by user".into()),
                    });
                }
                count += 1;
            }
        }
        let sender_ids: Vec<u64> = self
            .senders
            .keys()
            .copied()
            .filter(|id| target.is_none_or(|t| t == *id))
            .collect();
        for id in sender_ids {
            if let Some(s) = self.senders.remove(&id) {
                self.close_in_background(s);
                self.outbound_extended_ids.remove(&id);
                self.display_paths.remove(&id);
                coordinator.unregister_outbound_stream(id);
                if notify_peer {
                    let _ = coordinator.send_control_message(ControlMessage::WindowStreamStop {
                        stream_id: id,
                        reason: Some("Stopped by user".into()),
                    });
                }
                count += 1;
            }
        }
        let receiver_ids: Vec<u64> = self
            .receivers
            .keys()
            .chain(&self.opening)
            .copied()
            .filter(|id| target.is_none_or(|t| t == *id))
            .collect();
        for id in receiver_ids {
            let receiver = self.receivers.remove(&id);
            if self.opening.remove(&id) || receiver.is_some() {
                self.close_in_background(receiver);
                if notify_peer {
                    let _ = coordinator.send_control_message(ControlMessage::WindowStreamStop {
                        stream_id: id,
                        reason: Some("Stopped by viewer".into()),
                    });
                }
                count += 1;
            }
        }
        coordinator.set_extended_display_active(self.has_extended_display());
        count
    }
}

/// Logs when `session` blocks its thread. The mouse stands still for that time, because the session
/// is also what moves it.
async fn watched<T>(session: impl Future<Output = T>) -> T {
    const TOO_LONG: Duration = Duration::from_millis(80);
    let mut session = std::pin::pin!(session);
    std::future::poll_fn(|cx| {
        let start = Instant::now();
        held_up::start();
        let result = session.as_mut().poll(cx);
        let took = start.elapsed();
        if took > TOO_LONG {
            let (step, step_took) = held_up::longest();
            tracing::warn!(?took, step, ?step_took, "something held up the mouse");
        }
        result
    })
    .await
}

/// Runs one session until it ends, and says whether it was the main one. `replaced` gets the
/// session that takes over, if any.
async fn run_active_session(
    (session, dialed): NewSession,
    app: &App,
    video: Option<(VideoStreamBroker, u16)>,
    replaced: &NextSession,
    is_p2p: bool,
) -> (SessionExitReason, bool) {
    let App {
        local_peer_id,
        args,
        config,
        store,
        wifi,
        file_links,
        shutdown_flag,
        shutdown,
        ..
    } = app;
    let local_peer_id = *local_peer_id;
    step("the start: thread priority");
    let _boost = SessionBoost::shared();
    step("the start: Wi-Fi mode");
    #[cfg(target_os = "windows")]
    let _wifi_guard = WifiLowLatencyGuard::new();
    step("the start: saving the PC");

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

    let remote_ip = session.remote_udp_addr().ip();
    let session_is_initiator = session.is_initiator();
    let session_remote_tcp_ip = session.remote_tcp_ip();

    let (cmd_tx, mut cmd_rx) = mpsc::channel::<DaemonCommand>(64);
    let port = match dialed {
        Some(addr) if addr.ip() == remote_ip => addr.port(),
        _ => args.listen_port,
    };
    let endpoint = SocketAddr::new(remote_ip, port);
    let (own_state, mut is_main, initial_config, preferred_edge, saved_links) = {
        let mut guard = app.lock();
        let is_main = guard.claim_main(remote_peer_id);
        let own_state = Arc::new(Mutex::new(guard.for_another_peer()));
        if !is_main {
            guard.others.push(Arc::clone(&own_state));
        }
        guard.last_error = None;
        if !is_p2p {
            guard.peers.remember(remote_peer_id, endpoint);
        }
        let saved_links: Vec<MonitorLink> = guard
            .links
            .iter()
            .filter(|l| l.source_peer == remote_peer_id || l.target_peer == remote_peer_id)
            .cloned()
            .collect();
        (
            own_state,
            is_main,
            guard.config.clone(),
            guard.edge_for_new_session(remote_peer_id),
            saved_links,
        )
    };
    let mut ipc_state: &SharedState = if is_main { &app.state } else { &own_state };
    let local_p2p_cap = {
        let mut guard = ipc_state.lock().expect("ipc snapshot mutex");
        guard.cmd_tx = Some(cmd_tx);
        guard.connected_peer = Some(remote_peer_id);
        guard.connected_peer_name = Some(remote_name.clone());
        guard.peer_drivers = None;
        guard.peer_problem = None;
        guard.connection_status = if is_p2p {
            format!("Connected to {remote_name} (Direct P2P)")
        } else {
            format!("Connected to {remote_name}")
        };
        guard.end_p2p();
        if is_p2p {
            guard.config.p2p_active = true;
            guard.config.p2p_enabled = true;
        } else {
            guard.saved_lan_addr = Some(endpoint);
            guard.p2p_remote_cap = None;
        }
        guard.refresh_p2p_status();
        guard.p2p_local_cap.clone()
    };
    persist_state_prefs(&app.state);
    step("the start: input and clipboard");

    let session = Arc::new(session);
    let for_background = Arc::clone(&session);
    // File copy messages come from worker threads and are sent from the session loop.
    let (file_out_tx, file_out_rx) = flume::unbounded::<ControlMessage>();
    let file_link = file_links.connect(remote_peer_id, file_out_tx);
    let (problem_tx, problem_rx) = flume::unbounded::<String>();
    let mut devices = DeviceLink::new(
        Arc::clone(&session) as Arc<dyn TransportSession>,
        problem_tx,
    );
    let seat = app.input.seat();
    if is_main {
        seat.make_main();
    }
    let mut coordinator = SessionCoordinator::start_full(
        session,
        local_peer_id,
        Box::new(seat.clone()),
        create_platform_emulation(),
        create_platform_window_mgr(local_peer_id, &args.display_name),
        create_platform_clipboard(Arc::clone(&file_link)),
        Some(app.overlay_tx.clone()),
        config.network_quality,
        args.forward,
        initial_config.clipboard_enabled,
    )
    .expect("start SessionCoordinator");
    coordinator.set_file_transfer(
        Arc::clone(file_link.server()),
        Arc::clone(file_link.fetcher()),
    );
    coordinator.set_options(initial_config.options);
    let (device_ev_tx, device_ev_rx) = flume::unbounded::<ControlMessage>();
    coordinator.set_device_event_sender(device_ev_tx);
    devices.set_options(&initial_config.options);
    let (p2p_ev_tx, p2p_ev_rx) = flume::unbounded::<ControlMessage>();
    coordinator.set_p2p_event_sender(p2p_ev_tx);
    let (stream_ev_tx, stream_ev_rx) = flume::unbounded::<ControlMessage>();
    coordinator.set_stream_event_sender(stream_ev_tx);
    let (drag_stream_tx, drag_stream_rx) = flume::unbounded::<(WindowId, i32, i32)>();
    coordinator.set_drag_stream_sender(drag_stream_tx);
    let (drag_release_tx, drag_release_rx) = flume::unbounded::<()>();
    coordinator.set_drag_release_tx(drag_release_tx);
    let (viewer_return_tx, viewer_return_rx) = flume::unbounded::<WindowId>();
    coordinator.set_viewer_return_sender(viewer_return_tx);
    let (exit_fs_tx, exit_fs_rx) = flume::unbounded::<()>();
    coordinator.set_exit_fullscreen_tx(exit_fs_tx);
    coordinator.set_mouse_scale(
        initial_config.dpi_scaling_enabled,
        initial_config.mouse_sensitivity_pct,
    );
    coordinator.set_cursor_locked(initial_config.cursor_locked);

    let mut video_streams = ActiveVideoStreams::new(
        session_is_initiator,
        session_remote_tcp_ip,
        false,
        StreamQualityPreset::from_str_lossy(&initial_config.stream_quality_preset),
        video,
    );
    // Only the main session has these, see `take_main_role`.
    coordinator.set_unified_alt_tab(false);
    coordinator.set_window_streaming_flags(false, false);
    video_streams.with_another_pc = !is_main;
    if is_main {
        take_main_role(&initial_config, &mut coordinator, &mut video_streams);
    }

    let _ = coordinator.send_control_message(direct_link_sync(&local_p2p_cap));
    let for_wake = Arc::clone(&for_background);
    tokio::task::spawn_blocking(move || {
        let adapters = kvm_discovery::wake::own_adapters();
        let _ = for_wake.send_control(ControlMessage::WakeAdapters { adapters });
    });
    video_streams.allow_hevc(initial_config.options.hevc);
    tell_video_codecs(Arc::clone(&for_background), Arc::clone(&app.state));

    for link in saved_links {
        coordinator.add_monitor_link(link);
    }

    if let Err(err) = coordinator.sync_local_windows() {
        tracing::warn!(%err, "initial local window sync failed");
    }
    step("the start: monitors");
    if let Err(err) = coordinator.sync_local_monitors() {
        tracing::warn!(%err, "initial local monitor sync failed");
    }
    step("the start: the rest");
    sync_ipc_snapshot(
        ipc_state,
        &coordinator,
        local_peer_id,
        remote_peer_id,
        &remote_name,
        video_streams.ipc_items(),
    );

    let window_changes = app.window_changes.subscribe();

    let (thumb_tx, mut thumb_rx) = mpsc::channel::<Vec<(WindowId, Vec<u8>)>>(4);
    let mut thumb_in_flight = false;
    if coordinator.is_unified_alt_tab() {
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

    let resume_extended = is_main && {
        let mut guard = ipc_state.lock().expect("ipc snapshot mutex");
        let resume = guard.resume_extend_peer == Some(remote_peer_id);
        if resume {
            guard.resume_extend_peer = None;
        }
        resume && guard.config.window_streaming_enabled
    };
    if resume_extended {
        let state = Arc::clone(ipc_state);
        tokio::spawn(async move {
            // Wait for the peer monitor list so the resolution can be matched again.
            tokio::time::sleep(Duration::from_millis(1500)).await;
            if let Err(err) = turn_on_virtual_display(&state).await {
                tracing::warn!(%err, "could not turn the virtual monitor back on");
                if let Ok(mut guard) = state.lock() {
                    guard.last_error = Some(err);
                }
            }
        });
    }

    let mut clipboard_tick = tokio::time::interval(Duration::from_millis(250));
    clipboard_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut edge_tick = tokio::time::interval(Duration::from_millis(4));
    edge_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut cursor_tick = tokio::time::interval(Duration::from_millis(16));
    cursor_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut ipc_sync_tick = tokio::time::interval(Duration::from_millis(250));
    ipc_sync_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut debounce_tick = tokio::time::interval(Duration::from_millis(200));
    debounce_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut thumb_tick = tokio::time::interval(Duration::from_millis(15_000));
    thumb_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Windows can turn the screen off after one minute at the earliest.
    let mut awake_tick = tokio::time::interval(Duration::from_secs(25));
    awake_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let (mut direct_link, link_events) = LinkSession::new(
        Arc::clone(wifi),
        Arc::clone(&for_background) as Arc<dyn TransportSession>,
        args.listen_port,
        local_peer_id < remote_peer_id,
        is_p2p,
    );
    let mut exit_reason = SessionExitReason::Disconnected;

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
                        if let Some(link) = direct_link.ready() {
                            tracing::info!(%reason, "the LAN is gone, going on over direct Wi-Fi");
                            exit_reason = SessionExitReason::SwitchToDirectP2p(link);
                            break;
                        }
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
                        if let Some(link) = direct_link.ready() {
                            tracing::info!(%err, "the LAN is gone, going on over direct Wi-Fi");
                            exit_reason = SessionExitReason::SwitchToDirectP2p(link);
                            break;
                        }
                        tracing::error!(%err, "session terminated with error");
                        let mut guard = ipc_state.lock().expect("ipc snapshot mutex");
                        guard.last_error = Some(format!("Session error: {err}"));
                        break;
                    }
                }
            }
            Ok(p2p_msg) = p2p_ev_rx.recv_async() => {
                step("a message about the connection");
                match p2p_msg {
                    ControlMessage::WakeAdapters { adapters } => {
                        app.lock().peers.set_wake_adapters(remote_peer_id, adapters);
                        persist_state_prefs(&app.state);
                    }
                    ControlMessage::DirectLinkCapabilitySync {
                        supported,
                        adapter_name,
                        device_name,
                        reason,
                    } => {
                        tracing::info!(
                            supported,
                            %adapter_name,
                            %device_name,
                            %reason,
                            "Received remote Wi-Fi Direct capability sync"
                        );
                        let mut guard = ipc_state.lock().expect("ipc snapshot mutex");
                        guard.p2p_remote_cap = Some(DirectLinkCapability {
                            supported,
                            adapter_name,
                            device_name,
                            reason,
                        });
                        guard.refresh_p2p_status();
                    }
                    message @ (ControlMessage::DirectLinkStep { .. }
                    | ControlMessage::DirectLinkResult { .. }
                    | ControlMessage::DirectLinkOffer { .. }) => direct_link.on_message(message, is_main),
                    ControlMessage::SessionEnd => {
                        coordinator.close_session();
                        break;
                    }
                    ControlMessage::DirectLinkTeardown => {
                        replaced.expected.store(true, Ordering::Release);
                        let lan_addr = ipc_state.lock().expect("ipc snapshot mutex").saved_lan_addr;
                        coordinator.close_session();
                        if let Some(lan) = lan_addr {
                            exit_reason = SessionExitReason::SwitchToLan {
                                lan_addr: lan,
                                is_client: false,
                            };
                        }
                        break;
                    }
                    _ => {}
                }
            }
            Ok(event) = link_events.recv_async() => {
                step("the direct link");
                let mut guard = ipc_state.lock().expect("ipc snapshot mutex");
                match event {
                    LinkEvent::Started => guard.start_p2p(),
                    LinkEvent::Progress(text) => guard.p2p_progress = text,
                    LinkEvent::Over => guard.end_p2p(),
                    LinkEvent::Failed(trouble) => {
                        guard.end_p2p();
                        guard.last_error = Some(match trouble {
                            Trouble::Failed(why) => why,
                            Trouble::Cancelled => {
                                "Direct Wi-Fi was turned off on the other PC.".into()
                            }
                            Trouble::Firewall => "Windows Firewall blocks direct Wi-Fi on both PCs. \
                                Turn it on again and allow the change Windows asks about."
                                .into(),
                        });
                    }
                    LinkEvent::Switch(link) => {
                        drop(guard);
                        replaced.expected.store(true, Ordering::Release);
                        // The other PC still needs the answer.
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        coordinator.close_session();
                        exit_reason = SessionExitReason::SwitchToDirectP2p(link);
                        break;
                    }
                }
                guard.refresh_p2p_status();
            }
            Some(cmd) = cmd_rx.recv() => {
                step("a command");
                match cmd {
                    DaemonCommand::ResyncP2pCapability => {
                        let cap = {
                            ipc_state
                                .lock()
                                .expect("ipc snapshot mutex")
                                .p2p_local_cap
                                .clone()
                        };
                        let _ = coordinator.send_control_message(direct_link_sync(&cap));
                    }
                    DaemonCommand::SetDirectP2p { enabled: true } => {
                        if !is_p2p {
                            ipc_state.lock().expect("ipc snapshot mutex").start_p2p();
                            direct_link.turn_on();
                        }
                    }
                    DaemonCommand::SetDirectP2p { enabled: false } => {
                        if is_p2p {
                            let lan_addr = {
                                ipc_state.lock().expect("ipc snapshot mutex").saved_lan_addr
                            };
                            let _ = coordinator
                                .send_control_message(ControlMessage::DirectLinkTeardown);
                            tokio::time::sleep(Duration::from_millis(250)).await;
                            coordinator.close_session();
                            if let Some(lan) = lan_addr {
                                exit_reason = SessionExitReason::SwitchToLan {
                                    lan_addr: lan,
                                    is_client: true,
                                };
                            }
                            break;
                        }
                        direct_link.turn_off().await;
                        ipc_state.lock().expect("ipc snapshot mutex").end_p2p();
                    }
                    DaemonCommand::SetWindowStreaming {
                        enabled,
                        drag_to_stream,
                        quality_preset,
                        reply,
                    } => {
                        let preset = StreamQualityPreset::from_str_lossy(&quality_preset);
                        video_streams.enabled = enabled;
                        if video_streams.preset != preset {
                            video_streams.preset = preset;
                            video_streams.send_quality_to_senders(&coordinator);
                        }
                        coordinator.set_window_streaming_flags(enabled, drag_to_stream);
                        if !enabled {
                            let _ = video_streams.stop_matching(None, &mut coordinator, true);
                        }
                        let cfg = {
                            let mut guard = ipc_state.lock().expect("ipc snapshot mutex");
                            guard.config.window_streaming_enabled = enabled;
                            guard.config.drag_to_stream_enabled = drag_to_stream;
                            guard.config.stream_quality_preset = preset.to_string();
                            guard.active_streams = video_streams.ipc_items();
                            guard.config.clone()
                        };
                        let _ = reply.send(cfg);
                    }
                    DaemonCommand::StartWindowStream { window_id, reply } => {
                        let res = video_streams.start_outbound_window(
                            window_id,
                            StreamSpawnMode::NormalWindow,
                            &mut coordinator,
                        );
                        if res.is_ok() {
                            turn_on_virtual_display_for_sent_app(ipc_state, &coordinator);
                        }
                        let _ = reply.send(res);
                    }
                    DaemonCommand::OpenPeerWindow { window_id, reply } => {
                        video_streams.ask_for_window(window_id, reply, &coordinator);
                    }
                    DaemonCommand::StartDisplayStream { monitor_id, reply } => {
                        let res = video_streams.start_outbound_display(monitor_id, &mut coordinator);
                        let _ = reply.send(res);
                    }
                    DaemonCommand::SetOptions { options, reply } => {
                        coordinator.set_options(options);
                        devices.set_options(&options);
                        if options.hevc != video_streams.hevc_allowed {
                            video_streams.allow_hevc(options.hevc);
                            tell_video_codecs(Arc::clone(&for_background), Arc::clone(&app.state));
                        }
                        let cfg = ipc_state.lock().expect("ipc snapshot mutex").config.clone();
                        let _ = reply.send(cfg);
                    }
                    DaemonCommand::HoldDrivers { hold, reply } => {
                        devices.hold_drivers(hold);
                        let _ = reply.send(());
                    }
                    DaemonCommand::ResyncMonitors { monitors, outputs } => {
                        coordinator.note_display_change();
                        coordinator.set_local_monitors(monitors, &outputs);
                        video_streams.refresh_display_rects(&outputs, &mut coordinator);
                    }
                    DaemonCommand::ReturnParkedWindows { reply } => {
                        let returned = video_streams.return_parked_windows(&mut coordinator);
                        tokio::spawn(async move {
                            let _ = reply.send(returned.await.unwrap_or(0));
                        });
                    }
                    DaemonCommand::Disconnect => {
                        // Closing drops whatever is still queued, so let the message leave first.
                        let _ = coordinator.send_control_message(ControlMessage::SessionEnd);
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        coordinator.close_session();
                        break;
                    }
                    DaemonCommand::StopWindowStream { stream_id, reply } => {
                        let count = video_streams.stop_matching(stream_id, &mut coordinator, true);
                        let _ = reply.send(count);
                    }
                    other => handle_daemon_command(other, &mut coordinator, ipc_state),
                }
                sync_ipc_snapshot(
                    ipc_state,
                    &coordinator,
                    local_peer_id,
                    remote_peer_id,
                    &remote_name,
                    video_streams.ipc_items(),
                );
            }
            Ok(file_msg) = file_out_rx.recv_async() => {
                if let Err(err) = coordinator.send_control_message(file_msg) {
                    tracing::debug!(%err, "file copy message not sent");
                }
            }
            Ok(device_msg) = device_ev_rx.recv_async() => {
                step("sound, microphone and gamepads");
                devices.handle(device_msg);
            }
            Ok(problem) = problem_rx.recv_async() => {
                tracing::warn!("{problem}");
                ipc_state.lock().expect("ipc snapshot mutex").last_error = Some(problem);
            }
            Ok(stream_msg) = stream_ev_rx.recv_async() => {
                step("a message about a stream");
                video_streams.handle_control(stream_msg, &mut coordinator, ipc_state);
                sync_ipc_snapshot(
                    ipc_state,
                    &coordinator,
                    local_peer_id,
                    remote_peer_id,
                    &remote_name,
                    video_streams.ipc_items(),
                );
            }
            Ok((drag_wid, cx, cy)) = drag_stream_rx.recv_async() => {
                step("sending a dragged app");
                // Dragged again while already shown on the peer: reopen it at the cursor.
                video_streams.stop_window(drag_wid, &mut coordinator);
                let mode = StreamSpawnMode::DragAtCursor {
                    cursor_x: cx,
                    cursor_y: cy,
                };
                if !video_streams.park(drag_wid, Some(mode), &mut coordinator) {
                    video_streams.stream_dragged(drag_wid, mode, &mut coordinator, ipc_state);
                }
            }
            Ok(moved) = video_streams.moved_rx.recv_async() => {
                step("a moved app");
                video_streams.handle_moved(moved, &mut coordinator, ipc_state);
            }
            Ok(viewer) = viewer_return_rx.recv_async() => {
                step("returning an app");
                video_streams.return_viewer(viewer, &mut coordinator);
            }
            Ok(()) = drag_release_rx.recv_async() => {
                video_streams.finish_all_drag_follows();
            }
            Ok(()) = exit_fs_rx.recv_async() => {
                video_streams.exit_all_viewer_fullscreen();
            }
            Some(stream_ev) = video_streams.async_rx.recv() => {
                step("starting a stream");
                video_streams.handle_async(stream_ev, &mut coordinator, ipc_state);
                sync_ipc_snapshot(
                    ipc_state,
                    &coordinator,
                    local_peer_id,
                    remote_peer_id,
                    &remote_name,
                    video_streams.ipc_items(),
                );
            }
            Ok((stream_id, event)) = video_streams.input_rx.recv_async() => {
                step("input for an app from the other PC");
                coordinator.send_stream_input(stream_id, event);
            }
            Ok(request) = video_streams.request_rx.recv_async() => {
                let _ = coordinator.send_control_message(match request {
                    ViewerRequest::Keyframe(stream_id) => {
                        ControlMessage::WindowStreamKeyframeReq { stream_id }
                    }
                    ViewerRequest::NoHevc => ControlMessage::VideoCodecs { hevc: false },
                });
            }
            Ok((stream_id, reason)) = video_streams.ended_rx.recv_async() => {
                step("ending a stream");
                video_streams.handle_ended(stream_id, reason, &mut coordinator, ipc_state);
                sync_ipc_snapshot(
                    ipc_state,
                    &coordinator,
                    local_peer_id,
                    remote_peer_id,
                    &remote_name,
                    video_streams.ipc_items(),
                );
            }
            Some(captured_thumbs) = thumb_rx.recv() => {
                step("previews");
                thumb_in_flight = false;
                coordinator.apply_local_thumbnails(captured_thumbs);
            }
            _ = clipboard_tick.tick() => {
                step("the clipboard");
                if let Err(err) = coordinator.sync_clipboard_now() {
                    tracing::debug!(%err, "clipboard poll skipped");
                }
            }
            _ = edge_tick.tick(), if !coordinator.topology().links().is_empty() && !coordinator.is_forwarding_active() => {
                step("where the cursor is");
                let _ = coordinator.watch_cursor();
            }
            _ = cursor_tick.tick(), if coordinator.has_pointed_stream() => {
                step("the cursor of a stream");
                coordinator.sync_stream_cursor();
                step("the size of streamed apps");
                coordinator.keep_viewer_sizes();
            }
            Ok(()) = window_changes.recv_async() => windows_dirty = true,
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
            _ = awake_tick.tick() => {
                step("keeping the screen on");
                if kvm_input_capture::idle_for() < awake_tick.period() {
                    let keep_others = app.lock().config.options.keep_awake;
                    coordinator.keep_awake(keep_others || !video_streams.receivers.is_empty());
                }
            }
            _ = ipc_sync_tick.tick() => {
                step("the main PC and the edge");
                if let (false, Some(link)) = (replaced.arrived.is_empty(), direct_link.ready()) {
                    coordinator.close_session();
                    exit_reason = SessionExitReason::SwitchToDirectP2p(link);
                    break;
                }
                if !replaced.arrived.is_empty() {
                    tracing::info!(peer = %remote_name, "a new connection takes over");
                    coordinator.close_session();
                    break;
                }
                if !is_main && app.lock().claim_main(remote_peer_id) {
                    is_main = true;
                    ipc_state = &app.state;
                    let config = app.move_to_main(&own_state);
                    seat.make_main();
                    take_main_role(&config, &mut coordinator, &mut video_streams);
                    let _ = coordinator.send_control_message(direct_link_sync(&app.lock().p2p_local_cap));
                }
                if let Some(edge) = app.edge_to_move_to(remote_peer_id, ipc_state) {
                    let links = coordinator.topology().links();
                    if let Some(link) = links.iter().find(|l| l.source_peer == local_peer_id).cloned() {
                        coordinator.set_monitor_link_and_sync(MonitorLink {
                            source_edge: edge,
                            ..link
                        });
                        app.lock().peers.set_edge(remote_peer_id, edge);
                        persist_state_prefs(&app.state);
                    }
                }
                let own_drivers = {
                    let guard = app.lock();
                    guard.local_devices_known.then_some(guard.local_devices.drivers)
                };
                if let Some(drivers) = own_drivers {
                    devices.set_own_drivers(drivers);
                }
                step("the lock screen check");
                coordinator.leave_unusable_pc();
                step("the state for the window");
                {
                    let mut state = ipc_state.lock().expect("ipc snapshot mutex");
                    state.peer_drivers = devices.peer_drivers();
                    state.peer_problem = coordinator.peer_problem();
                }
                step("the waiting cursor");
                coordinator.keep_cursor_parked();
                step("gamepads");
                devices.set_gamepad_active(
                    coordinator.is_forwarding_active()
                        || video_streams
                            .viewer_windows()
                            .keys()
                            .any(|w| coordinator.switcher().is_foreground_window(*w)),
                );
                step("apps on the virtual monitor");
                video_streams.sync_parked_windows(&mut coordinator);
                step("the taskbar");
                video_streams.follow_sent_app_picked_here(&mut coordinator);
                step("viewers");
                coordinator.set_viewer_windows(&video_streams.viewer_windows());
                video_streams.sync_viewer_icons(&coordinator);
                step("scales");
                video_streams.sync_viewer_scales(&coordinator);
                video_streams.sync_virtual_scale(&coordinator);
                step("the state for the window");
                sync_ipc_snapshot(
                    ipc_state,
                    &coordinator,
                    local_peer_id,
                    remote_peer_id,
                    &remote_name,
                    video_streams.ipc_items(),
                );
            }
        }
    }

    if coordinator.ended_by_peer() {
        tracing::info!("disconnected by the user on the other PC");
        app.lock().peers.forget(remote_peer_id);
        persist_state_prefs(&app.state);
        exit_reason = SessionExitReason::Disconnected;
    }
    let may_return =
        !shutdown_flag.load(Ordering::Acquire) && app.lock().peers.wants(remote_peer_id);
    file_links.disconnect(remote_peer_id, may_return);

    let _ = video_streams.stop_matching(None, &mut coordinator, true);
    drop(video_streams.return_parked_windows(&mut coordinator));
    coordinator.clear_outbound_streams();
    if !window_moves::finished(Duration::from_secs(2)).await {
        tracing::warn!("an app takes long to go back to this screen");
    }
    video_streams
        .wait_until_closed(Duration::from_secs(2))
        .await;
    step("the end");
    if !is_main {
        let mut guard = app.lock();
        guard.others.retain(|state| !Arc::ptr_eq(state, &own_state));
        return (exit_reason, false);
    }
    let resume_later = !shutdown_flag.load(Ordering::Acquire) && vdd_marker_set();
    release_virtual_display().await;
    step("the end");

    let mut guard = app.lock();
    guard.resume_extend_peer = (resume_later && may_return).then_some(remote_peer_id);
    guard.main_kept_for = may_return.then(|| (remote_peer_id, Instant::now() + KEEP_MAIN));
    guard.cmd_tx = None;
    guard.connected_peer = None;
    guard.connected_peer_name = None;
    guard.active_peer = None;
    guard.active_streams.clear();
    guard.windows.clear();
    guard.streamed_windows.clear();
    guard.monitors.retain(|m| m.peer_id == local_peer_id);
    guard.diagnostics = DiagnosticsSnapshot::default();
    if matches!(exit_reason, SessionExitReason::Disconnected) {
        guard.p2p_remote_cap = None;
        guard.end_p2p();
    }
    drop(guard);
    (exit_reason, true)
}

/// How long the main place is kept for a PC whose connection dropped.
const KEEP_MAIN: Duration = Duration::from_secs(20);

/// Turns on what only one session can have at a time.
fn take_main_role(
    config: &DaemonConfigSummary,
    coordinator: &mut SessionCoordinator,
    video_streams: &mut ActiveVideoStreams,
) {
    coordinator.set_unified_alt_tab(config.unified_alt_tab);
    coordinator.set_window_streaming_flags(
        config.window_streaming_enabled,
        config.drag_to_stream_enabled,
    );
    video_streams.with_another_pc = false;
    video_streams.enabled = config.window_streaming_enabled;
    video_streams.preset = StreamQualityPreset::from_str_lossy(&config.stream_quality_preset);
}

fn direct_link_sync(cap: &DirectLinkCapability) -> ControlMessage {
    ControlMessage::DirectLinkCapabilitySync {
        supported: cap.supported,
        adapter_name: cap.adapter_name.clone(),
        device_name: cap.device_name.clone(),
        reason: cap.reason.clone(),
    }
}

impl App {
    /// The session of `own` got the main place. Returns the settings to go on with.
    fn move_to_main(&self, own: &SharedState) -> DaemonConfigSummary {
        let mut guard = self.lock();
        guard.others.retain(|state| !Arc::ptr_eq(state, own));
        let mut own = own.lock().expect("ipc snapshot mutex");
        guard.cmd_tx = own.cmd_tx.take();
        guard.connected_peer_name = own.connected_peer_name.take();
        guard.connection_status = std::mem::take(&mut own.connection_status);
        guard.saved_lan_addr = own.saved_lan_addr;
        guard.p2p_remote_cap = own.p2p_remote_cap.take();
        guard.peer_drivers = own.peer_drivers;
        guard.links = std::mem::take(&mut own.links);
        guard.placed_at = own.placed_at;
        guard.refresh_p2p_status();
        guard.config.clone()
    }

    /// Another PC was put at the edge where `peer` is. The one that was put there last stays, and
    /// `peer` gets a free edge.
    fn edge_to_move_to(&self, peer: PeerId, own: &SharedState) -> Option<ScreenEdge> {
        let guard = self.lock();
        let mut mine = None;
        let mut others = Vec::new();
        let mut note = |state: &IpcSnapshotState, is_mine: bool| {
            let place = state.connected_peer.and_then(|p| state.edge_of(p));
            if let Some(place) = place {
                let entry = (place, state.placed_at, state.connected_peer);
                if is_mine {
                    mine = Some(entry);
                } else {
                    others.push(entry);
                }
            }
        };
        note(&guard, Arc::ptr_eq(own, &self.state));
        for other in &guard.others {
            note(
                &other.lock().expect("ipc snapshot mutex"),
                Arc::ptr_eq(own, other),
            );
        }
        let (place, at, _) = mine?;
        let rival = others
            .iter()
            .any(|(p, t, id)| *p == place && (*t, *id) > (at, Some(peer)));
        let taken: Vec<ScreenEdge> = others
            .iter()
            .filter(|((monitor, _), ..)| *monitor == place.0)
            .map(|((_, edge), ..)| *edge)
            .collect();
        rival.then(|| free_edge(&taken)).flatten()
    }
}

fn handle_daemon_command(
    cmd: DaemonCommand,
    coordinator: &mut SessionCoordinator,
    ipc_state: &SharedState,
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
        DaemonCommand::SetCursorLocked { locked, reply } => {
            coordinator.set_cursor_locked(locked);
            let cfg = {
                let mut guard = ipc_state.lock().expect("ipc snapshot mutex");
                guard.config.cursor_locked = coordinator.is_cursor_locked();
                guard.active_peer = coordinator
                    .is_forwarding_active()
                    .then_some(guard.connected_peer)
                    .flatten();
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
        DaemonCommand::Disconnect
        | DaemonCommand::HoldDrivers { .. }
        | DaemonCommand::SetOptions { .. }
        | DaemonCommand::ResyncP2pCapability
        | DaemonCommand::SetDirectP2p { .. }
        | DaemonCommand::SetWindowStreaming { .. }
        | DaemonCommand::StartWindowStream { .. }
        | DaemonCommand::OpenPeerWindow { .. }
        | DaemonCommand::StartDisplayStream { .. }
        | DaemonCommand::StopWindowStream { .. }
        | DaemonCommand::ResyncMonitors { .. }
        | DaemonCommand::ReturnParkedWindows { .. } => {}
    }
}

/// Which app on the virtual monitor a click on its taskbar button was for, if any. The click
/// minimizes the app when it was active and activates it otherwise. After a minimize Windows
/// activates the next window by itself, which may be another such app, so one click is passed on
/// at most once per `just_clicked` period, and only while the cursor is on the taskbar.
fn taskbar_click(
    minimized: Option<WindowId>,
    newly_active: Option<WindowId>,
    cursor_on_taskbar: bool,
    just_clicked: bool,
) -> Option<WindowId> {
    if !cursor_on_taskbar || just_clicked {
        return None;
    }
    minimized.or(newly_active)
}

/// The app name is the exe file name, which may carry a version, such as `yestkvm-0.1.0-beta.3`.
pub fn is_own_window(app_name: &str, title: &str) -> bool {
    app_name.to_ascii_lowercase().starts_with("yestkvm") && title.contains("Yest KVM")
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_proto::LinkAnswer;

    /// Someone quits Yest KVM and opens it again while the first one is still closing.
    #[tokio::test]
    async fn the_window_gets_its_endpoint_when_another_copy_closes_late() {
        #[cfg(windows)]
        let endpoint = format!(r"\\.\pipe\yestkvm-test-{}", std::process::id());
        #[cfg(not(windows))]
        let endpoint = format!("/tmp/yestkvm-test-{}.sock", std::process::id());
        let closing = IpcServer::bind(endpoint.as_str()).unwrap();
        let opened = tokio::spawn({
            let endpoint = endpoint.clone();
            async move { bind_ipc_server(&endpoint).await }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        // Elsewhere a second one can take the endpoint right away.
        assert!(cfg!(not(windows)) || !opened.is_finished());

        drop(closing);
        let mut server = tokio::time::timeout(Duration::from_secs(10), opened)
            .await
            .expect("it never got the endpoint")
            .unwrap();
        let (accepted, client) = tokio::join!(server.accept(), IpcClient::connect(&endpoint));
        assert!(accepted.is_ok() && client.is_ok());
    }

    #[test]
    fn own_window_is_recognised_when_the_exe_is_renamed() {
        assert!(is_own_window("yestkvm", "Yest KVM"));
    }

    #[test]
    fn one_taskbar_click_toggles_one_app() {
        let (orca, chrome) = (Some(WindowId(1)), Some(WindowId(2)));
        // The active app was clicked: Windows minimized it.
        assert_eq!(taskbar_click(orca, None, true, false), orca);
        // Windows then activates the next app by itself while the cursor is still there.
        assert_eq!(taskbar_click(None, chrome, true, true), None);
        // A click on an app that was not active activates it.
        assert_eq!(taskbar_click(None, orca, true, false), orca);
        // Activated some other way, such as Windows Alt+Tab or Win+M.
        assert_eq!(taskbar_click(None, orca, false, false), None);
        assert_eq!(taskbar_click(orca, None, false, false), None);
        assert!(is_own_window("yestkvm-0.1.0-beta.3", "Yest KVM"));
        assert!(!is_own_window("chrome", "Yest KVM on GitHub"));
    }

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

    fn quality_test_streams() -> ActiveVideoStreams {
        ActiveVideoStreams::new(
            true,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            true,
            StreamQualityPreset::Balanced,
            None,
        )
    }

    #[test]
    fn the_viewers_quality_survives_the_trip_to_the_sending_pc() {
        for preset in [
            StreamQualityPreset::Lite,
            StreamQualityPreset::Balanced,
            StreamQualityPreset::GameLowLatency,
            StreamQualityPreset::from_str_lossy("custom native 120fps 40mbps"),
            StreamQualityPreset::from_str_lossy("custom 1440p 30fps 8mbps"),
        ] {
            let ControlMessage::WindowStreamQuality {
                max_height,
                fps,
                bitrate_kbps,
                ..
            } = quality_message(7, preset)
            else {
                panic!("not a quality message");
            };
            let got = StreamQualityPreset::custom(max_height, u32::from(fps), bitrate_kbps);
            assert_eq!(got.max_dimensions(), preset.max_dimensions(), "{preset}");
            assert_eq!(got.max_fps(), preset.max_fps(), "{preset}");
            assert_eq!(got.bitrate_kbps(), preset.bitrate_kbps(), "{preset}");
        }
    }

    #[tokio::test]
    async fn a_stream_not_started_yet_takes_the_viewers_quality() {
        let mut streams = quality_test_streams();
        let wanted = StreamQualityPreset::from_str_lossy("custom native 60fps 40mbps");
        assert!(!streams.apply_viewer_quality(3, wanted));

        streams.pending_outbound.insert(
            3,
            PendingOutboundOffer {
                stream_id: 3,
                target: StreamTarget::Window(WindowId(9)),
                is_extended_virtual: false,
                display_path: None,
                title: String::new(),
                app_name: String::new(),
                enc_w: 1920,
                enc_h: 1080,
                preset: StreamQualityPreset::Balanced,
                stream_key: [0; 32],
                auth_token: [0; 32],
                broker_registered: false,
                answered: true,
                pending_socket: None,
            },
        );
        assert!(streams.apply_viewer_quality(3, wanted));
        assert_eq!(streams.pending_outbound[&3].preset, wanted);
    }

    /// Two PCs connected over loopback; the first has `windows` open.
    async fn two_pcs(windows: Vec<WindowInfo>) -> [(SessionCoordinator, ActiveVideoStreams); 2] {
        let any = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        let id_a = DeviceIdentity::load_or_create(&mut InMemorySecretStore::new()).unwrap();
        let id_b = DeviceIdentity::load_or_create(&mut InMemorySecretStore::new()).unwrap();
        let config = HybridConfig::default();
        let listener = HybridListener::bind(any, any, id_b.keypair.clone(), "B", config)
            .await
            .unwrap();
        let addr = listener.local_tcp_addr().unwrap();
        let allow = PeerAuthPolicy::TofuPairing(Arc::new(|_, _| Decision::Allow));
        let (a, b) = tokio::join!(
            HybridSession::connect_pairing(
                addr,
                any,
                &id_a.keypair,
                "A",
                allow.clone(),
                HybridConfig::default(),
            ),
            listener.accept(allow),
        );
        [(a.unwrap(), id_a, windows), (b.unwrap(), id_b, Vec::new())].map(|(sess, id, windows)| {
            let coordinator = SessionCoordinator::start_full(
                Arc::new(sess),
                id.peer_id(),
                Box::new(kvm_input_capture::mock::MockInputCapture::new()),
                Box::new(kvm_input_emulation::mock::MockInputEmulation::default()),
                Box::new(kvm_window_mgr::mock::MockWindowManager::new(windows)),
                Box::new(MockClipboardProvider::default()),
                None,
                NetworkQuality::WifiGood,
                false,
                false,
            )
            .unwrap();
            (coordinator, quality_test_streams())
        })
    }

    /// Steps `coordinator` until a stream message arrives, and returns it.
    async fn next_stream_message(coordinator: &mut SessionCoordinator) -> ControlMessage {
        let (tx, rx) = flume::unbounded();
        coordinator.set_stream_event_sender(tx);
        for _ in 0..20 {
            let _ = tokio::time::timeout(Duration::from_secs(2), coordinator.step())
                .await
                .expect("a message");
            if let Ok(msg) = rx.try_recv() {
                return msg;
            }
        }
        panic!("no stream message arrived");
    }

    /// Only messages: nothing is recorded or played on the PC that runs the tests.
    #[tokio::test]
    async fn sound_messages_cross_the_session_unchanged() {
        let [(sender, _s), (mut listener, _l)] = two_pcs(Vec::new()).await;
        let (tx, rx) = flume::unbounded();
        listener.set_device_event_sender(tx);
        let packets = [
            ControlMessage::SoundRequest { on: true },
            ControlMessage::SoundData {
                pcm: (0..1920).map(|i| i as u8).collect(),
            },
            ControlMessage::SoundError {
                message: "no device".into(),
            },
        ];
        for packet in &packets {
            sender.send_control_message(packet.clone()).unwrap();
        }
        let mut got = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            while got.len() < packets.len() {
                listener.step().await.unwrap();
                got.extend(rx.try_iter());
            }
        })
        .await
        .expect("sound messages");
        assert_eq!(got, packets);
    }

    /// The state of a PC that streams, for tests that use no real screen.
    fn quiet_state() -> SharedState {
        let mut state = IpcSnapshotState::new(
            PeerId::from_bytes([0u8; 32]),
            Vec::new(),
            serde_json::from_value(serde_json::json!({
                "display_name": "A",
                "listen_port": 0,
                "udp_port": 0,
                "clipboard_enabled": false,
                "unified_alt_tab": false,
                "network_profile": "",
            }))
            .unwrap(),
            None,
            true,
            DirectLinkCapability::default(),
            StreamCapabilities {
                supported: true,
                hw_encoder: false,
                encoder_name: String::new(),
                summary: String::new(),
            },
        );
        // Keeps the test from switching on the real virtual monitor of this PC.
        state.virtual_monitor_starting = true;
        Arc::new(Mutex::new(state))
    }

    #[tokio::test]
    async fn hevc_is_used_only_while_both_pcs_want_it() {
        let [
            (mut sender, mut sender_streams),
            (viewer, mut viewer_streams),
        ] = two_pcs(Vec::new()).await;
        let state = quiet_state();
        let used = Arc::clone(&sender_streams.hevc);
        let uses = || used.load(Ordering::Acquire);
        assert!(!uses(), "an older version says nothing and gets H.264");

        for (viewer_says, allowed_here, expected) in [
            (true, true, true),
            (true, false, false),
            (true, true, true),
            (false, true, false),
        ] {
            sender_streams.allow_hevc(allowed_here);
            viewer
                .send_control_message(ControlMessage::VideoCodecs { hevc: viewer_says })
                .unwrap();
            let msg = next_stream_message(&mut sender).await;
            sender_streams.handle_control(msg, &mut sender, &state);
            assert_eq!(uses(), expected, "{viewer_says} {allowed_here}");
        }
        viewer_streams.allow_hevc(true);
        assert!(!viewer_streams.hevc.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn an_app_picked_from_the_other_pc_is_offered_or_the_reason_comes_back() {
        // Not a real window handle on this PC.
        let app = WindowId(0xFFFF_FFF1);
        let [
            (mut has_app, mut has_app_streams),
            (mut wants, mut wants_streams),
        ] = two_pcs(vec![WindowInfo {
            peer_id: PeerId::from_bytes([0u8; 32]),
            peer_name: "A".into(),
            window_id: app,
            app_name: "notepad".into(),
            title: "notes.txt".into(),
            icon_hash: None,
            thumbnail_hash: None,
            is_elevated: false,
            last_active_ms: 1,
        }])
        .await;
        let state = quiet_state();

        // An open app: the other PC offers it.
        let (reply, mut answer) = oneshot::channel();
        wants_streams.ask_for_window(app, reply, &wants);
        let msg = next_stream_message(&mut has_app).await;
        assert_eq!(msg, ControlMessage::WindowStreamRequest { window_id: app });
        has_app_streams.handle_control(msg, &mut has_app, &state);
        let offer = next_stream_message(&mut wants).await;
        assert!(
            matches!(&offer, ControlMessage::WindowStreamOffer { window_id, title, .. }
                if *window_id == app && title == "notes.txt"),
            "{offer:?}"
        );
        assert!(answer.try_recv().is_err(), "answered before the offer");
        wants_streams.handle_control(offer, &mut wants, &state);
        assert_eq!(answer.await.unwrap(), Ok(()));

        // An app closed in the meantime, then streaming switched off there.
        let _ = next_stream_message(&mut has_app).await;
        for (window, enabled, reason) in [
            (WindowId(0xFFFF_FFF2), true, "no longer available"),
            (app, false, "Streaming is off on the other PC"),
        ] {
            has_app_streams.enabled = enabled;
            let (reply, answer) = oneshot::channel();
            wants_streams.ask_for_window(window, reply, &wants);
            let msg = loop {
                let msg = next_stream_message(&mut has_app).await;
                if matches!(msg, ControlMessage::WindowStreamRequest { .. }) {
                    break msg;
                }
            };
            has_app_streams.handle_control(msg, &mut has_app, &state);
            let declined = next_stream_message(&mut wants).await;
            wants_streams.handle_control(declined, &mut wants, &state);
            let err = answer.await.unwrap().unwrap_err();
            assert!(err.contains(reason), "{err}");
        }

        // Switched off here: nothing is sent at all.
        wants_streams.enabled = false;
        let (reply, answer) = oneshot::channel();
        wants_streams.ask_for_window(app, reply, &wants);
        assert!(answer.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn closing_a_stream_does_not_hold_up_the_session() {
        struct SlowEncoder;
        impl Drop for SlowEncoder {
            fn drop(&mut self) {
                std::thread::sleep(Duration::from_millis(400));
            }
        }
        let mut streams = ActiveVideoStreams::new(
            true,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            true,
            StreamQualityPreset::Balanced,
            None,
        );

        let start = Instant::now();
        streams.close_in_background(SlowEncoder);
        assert!(start.elapsed() < Duration::from_millis(200));

        streams.wait_until_closed(Duration::from_secs(5)).await;
        assert!(start.elapsed() >= Duration::from_millis(400));
        assert!(streams.closing.is_empty());
    }

    #[tokio::test]
    #[ignore = "opens real windows; run alone: cargo test -p kvm-daemon --lib -- --ignored a_viewer_opens"]
    async fn a_viewer_opens_without_holding_up_the_session() {
        let [(mut coordinator, mut streams), _peer] = two_pcs(Vec::new()).await;
        let state = quiet_state();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // What happens to the stream while its viewer is being opened.
        for (sid, meanwhile) in ["nothing", "stopped by the peer", "stopped here", "ended"]
            .into_iter()
            .enumerate()
        {
            let sid = sid as u64;
            let (socket, peer) = tokio::join!(TcpStream::connect(addr), listener.accept());
            let _peer = peer.unwrap();
            let offer = Box::new(InboundOfferMeta {
                stream_id: sid,
                window_id: WindowId(1),
                is_display: false,
                spawn_mode: StreamSpawnMode::NormalWindow,
                offer_drag_seq: 0,
                title: "Yest KVM test".into(),
                app_name: "test".into(),
                width: 640,
                height: 360,
                bitrate_kbps: 8_000,
                stream_key: [7; 32],
            });
            let start = Instant::now();
            streams.handle_async(
                StreamAsyncEvent::InboundSocketReady {
                    offer,
                    result: Ok(socket.unwrap()),
                },
                &mut coordinator,
                &state,
            );
            assert!(start.elapsed() < Duration::from_millis(20));
            assert!(streams.opening.contains(&sid));
            match meanwhile {
                "stopped by the peer" => streams.handle_control(
                    ControlMessage::WindowStreamStop {
                        stream_id: sid,
                        reason: None,
                    },
                    &mut coordinator,
                    &state,
                ),
                "stopped here" => {
                    assert_eq!(streams.stop_matching(Some(sid), &mut coordinator, true), 1);
                }
                "ended" => streams.handle_ended(sid, "gone".into(), &mut coordinator, &state),
                _ => {}
            }
            let opened = streams.async_rx.recv().await.unwrap();
            println!("{meanwhile}: opened after {:?}", start.elapsed());
            streams.handle_async(opened, &mut coordinator, &state);
            assert!(streams.opening.is_empty());
            assert_eq!(
                streams.receivers.contains_key(&sid),
                meanwhile == "nothing",
                "{meanwhile}"
            );
            assert_eq!(state.lock().unwrap().last_error, None);
        }
        assert_eq!(streams.stop_matching(None, &mut coordinator, true), 1);
        streams.wait_until_closed(Duration::from_secs(5)).await;
        assert!(streams.closing.is_empty());
    }

    /// Opens a window that takes `draws` to draw itself after every move, until it is closed.
    #[cfg(target_os = "windows")]
    fn window_that_draws_slowly(draws: Duration) -> WindowId {
        use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, GetWindowLongPtrW, MSG,
            PostQuitMessage, RegisterClassW, SetWindowLongPtrW, WINDOW_LONG_PTR_INDEX, WM_DESTROY,
            WM_WINDOWPOSCHANGED, WNDCLASSW, WS_EX_NOACTIVATE, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
        };
        use windows::core::w;
        const DRAWS_MS: WINDOW_LONG_PTR_INDEX = WINDOW_LONG_PTR_INDEX(0);
        unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            // SAFETY: Runs on the thread of the test's own window.
            unsafe {
                if msg == WM_WINDOWPOSCHANGED {
                    let ms = GetWindowLongPtrW(hwnd, DRAWS_MS);
                    std::thread::sleep(Duration::from_millis(ms as u64));
                }
                if msg == WM_DESTROY {
                    PostQuitMessage(0);
                }
                DefWindowProcW(hwnd, msg, w, l)
            }
        }
        let (tx, rx) = flume::bounded(1);
        std::thread::spawn(move || {
            // SAFETY: A window and its messages on this thread.
            unsafe {
                let class = WNDCLASSW {
                    lpfnWndProc: Some(proc),
                    cbWndExtra: 8,
                    lpszClassName: w!("yestkvm_test_draws_slowly"),
                    ..Default::default()
                };
                RegisterClassW(&raw const class);
                let hwnd = CreateWindowExW(
                    WS_EX_NOACTIVATE,
                    class.lpszClassName,
                    w!("Yest KVM test"),
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    900,
                    500,
                    400,
                    300,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();
                SetWindowLongPtrW(hwnd, DRAWS_MS, draws.as_millis() as isize);
                tx.send(WindowId(hwnd.0 as u64)).unwrap();
                let mut msg = MSG::default();
                while GetMessageW(&raw mut msg, None, 0, 0).0 > 0 {
                    DispatchMessageW(&raw const msg);
                }
            }
        });
        rx.recv().unwrap()
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    #[ignore = "opens a real window; run alone: cargo test -p kvm-daemon --lib -- --ignored draws_slowly"]
    async fn an_app_that_draws_slowly_does_not_hold_up_the_session() {
        use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, PostMessageW, WM_CLOSE};
        const DRAWS: Duration = Duration::from_millis(150);
        let window = window_that_draws_slowly(DRAWS);
        let hwnd = window.0 as usize;
        let place = move || {
            let mut r = RECT::default();
            // SAFETY: Reads the place of the test's own window.
            unsafe { GetWindowRect(HWND(hwnd as *mut _), &raw mut r) }.unwrap();
            (r.left, r.top, r.right, r.bottom)
        };
        let [(mut coordinator, mut streams), _peer] = two_pcs(vec![WindowInfo {
            peer_id: PeerId::from_bytes([0u8; 32]),
            peer_name: "A".into(),
            window_id: window,
            app_name: "test".into(),
            title: "draws slowly".into(),
            icon_hash: None,
            thumbnail_hash: None,
            is_elevated: false,
            last_active_ms: 1,
        }])
        .await;
        let state = quiet_state();
        // Stands in for the virtual monitor.
        let screen = (0, 0, 700, 450);
        coordinator.set_virtual_rects(vec![screen]);
        let on_it = || kvm_stream::window_in_rects(window.0, &[screen]) == Some(true);
        let target = StreamTarget::Window(window);
        let home = place();
        let mut longest = Duration::ZERO;
        let mut quick = |what: &str, start: Instant| {
            println!("{what}: {:?}", start.elapsed());
            longest = longest.max(start.elapsed());
        };

        // Dragged to the other PC: streamed once it is on the virtual monitor.
        let start = Instant::now();
        let mode = StreamSpawnMode::NormalWindow;
        assert!(streams.park(window, Some(mode), &mut coordinator));
        quick("park", start);
        let start = Instant::now();
        streams.sync_parked_windows(&mut coordinator);
        quick("a tick meanwhile", start);
        assert!(streams.parked.contains_key(&window) && !streams.is_target_active(&target));
        let moved = streams.moved_rx.recv_async().await.unwrap();
        assert!(start.elapsed() > DRAWS, "the window is not slow");
        let start = Instant::now();
        streams.handle_moved(moved, &mut coordinator, &state);
        quick("moved", start);
        assert!(on_it() && streams.moving.is_empty() && streams.is_target_active(&target));
        assert!(!streams.park(window, Some(mode), &mut coordinator), "there");

        // Its stream ends, so it comes back.
        let start = Instant::now();
        streams.stop_window(window, &mut coordinator);
        streams.sync_parked_windows(&mut coordinator);
        quick("send home", start);
        let moved = streams.moved_rx.recv_async().await.unwrap();
        streams.handle_moved(moved, &mut coordinator, &state);
        assert_eq!(place(), home);
        assert!(streams.parked.is_empty() && streams.moving.is_empty());

        // Everything is returned while an app is still on its way there.
        assert!(streams.park(window, Some(mode), &mut coordinator));
        let start = Instant::now();
        let returned = streams.return_parked_windows(&mut coordinator);
        quick("return all", start);
        assert_eq!(returned.await, Ok(1));
        assert_eq!(place(), home);
        for _ in 0..2 {
            let moved = streams.moved_rx.recv_async().await.unwrap();
            streams.handle_moved(moved, &mut coordinator, &state);
        }
        assert!(!streams.is_target_active(&target), "it was taken back");
        assert!(streams.parked.is_empty() && streams.moving.is_empty());

        // It is closed on the way.
        // SAFETY: Closes the test's own window.
        unsafe { PostMessageW(Some(HWND(hwnd as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0)) }
            .unwrap();
        tokio::time::sleep(DRAWS * 4).await;
        assert!(streams.park(window, None, &mut coordinator));
        let moved = streams.moved_rx.recv_async().await.unwrap();
        assert!(moved.2.is_err());
        streams.handle_moved(moved, &mut coordinator, &state);
        assert!(streams.parked.is_empty() && streams.moving.is_empty());
        assert!(streams.not_movable.contains(&window), "not tried again");
        assert!(longest < Duration::from_millis(40), "took {longest:?}");
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    #[ignore = "opens a real window; run alone: cargo test -p kvm-daemon --lib -- --ignored sizes_of_a_slow_app"]
    async fn sizes_of_a_slow_app_do_not_hold_up_the_session() {
        use crate::window_moves::{SentSizes, finished};
        use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
        use windows::Win32::UI::HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
        };
        use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, PostMessageW, WM_CLOSE};
        const DRAWS: Duration = Duration::from_millis(150);
        let window = window_that_draws_slowly(DRAWS);
        let hwnd = window.0 as usize;
        // SAFETY: Only changes how this thread sees sizes: in real pixels.
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        let settled = || async move {
            assert!(finished(Duration::from_secs(5)).await);
            tokio::time::sleep(DRAWS * 4).await;
            let mut r = RECT::default();
            // SAFETY: Reads the place of the test's own window.
            unsafe { GetWindowRect(HWND(hwnd as *mut _), &raw mut r) }.unwrap();
            (r.right - r.left, r.bottom - r.top)
        };
        let sizes = SentSizes::default();
        let own = settled().await;

        // Someone drags the edge of the viewer.
        let start = Instant::now();
        for more in 0..60 {
            sizes.set(window, (440 + more, 340 + more), &[]);
        }
        let mut longest = start.elapsed();
        let dragged = settled().await;
        assert!(start.elapsed() < DRAWS * 15, "every size was drawn");

        // The stream ends and starts again before the app is done.
        let start = Instant::now();
        sizes.set(window, (600, 420), &[]);
        sizes.undo(window);
        sizes.set(window, (520, 380), &[]);
        longest = longest.max(start.elapsed());
        let again = settled().await;
        let start = Instant::now();
        sizes.undo_all();
        longest = longest.max(start.elapsed());
        let back = settled().await;

        // SAFETY: Closes the test's own window.
        unsafe { PostMessageW(Some(HWND(hwnd as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0)) }
            .unwrap();
        println!("{own:?} {dragged:?} {again:?} {back:?}, longest {longest:?}");
        // The invisible border comes on top, and a scaled app can be a pixel off.
        let border = (dragged.0 - 499, dragged.1 - 399);
        assert!((0..40).contains(&border.0) && (0..40).contains(&border.1));
        assert!(again.0.abs_diff(520 + border.0) <= 2 && again.1.abs_diff(380 + border.1) <= 2);
        assert_eq!(back, own);
        assert!(longest < Duration::from_millis(40), "took {longest:?}");
    }

    /// Runs every two seconds while connected, so it has to be quick.
    #[test]
    fn looking_at_the_devices_of_this_pc_is_quick() {
        find_local_devices();
        let start = Instant::now();
        let found = find_local_devices();
        println!("{found:?} in {:?}", start.elapsed());
        assert!(start.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn settings_from_the_time_of_one_other_pc_are_kept() {
        let peer = PeerId::from_bytes([7; 32]);
        let addr: SocketAddr = "192.168.1.5:24800".parse().unwrap();
        let old = serde_json::json!({
            "unified_alt_tab": true,
            "preferred_edge": "Left",
            "last_peer": { "peer_id": peer, "addr": addr },
        });
        let prefs = parse_prefs(&old.to_string());
        assert!(prefs.unified_alt_tab);
        assert_eq!(
            prefs.peers.known,
            [LastPeer {
                peer_id: peer,
                addr
            }]
        );
        assert_eq!(prefs.peers.edge(peer), Some(ScreenEdge::Left));
        let saved = serde_json::to_string(&prefs).unwrap();
        let again = parse_prefs(&saved);
        assert_eq!(again.peers, prefs.peers);
        assert!(!saved.contains("last_peer"));
    }

    /// The app of one simulated PC on a port of its own.
    struct TestPc {
        app: Arc<App>,
        addr: SocketAddr,
        runs: tokio::task::JoinHandle<()>,
    }

    impl TestPc {
        async fn start(name: &str) -> Self {
            Self::start_with(name, true).await
        }

        async fn start_with(name: &str, pair: bool) -> Self {
            Self::start_on(name, pair, |port| Arc::new(WifiRadio::new(port))).await
        }

        async fn start_on(
            name: &str,
            pair: bool,
            wifi: impl FnOnce(u16) -> Arc<dyn Radio>,
        ) -> Self {
            // Below the ports that Windows gives to others in the meantime.
            static NEXT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
            let first = 20_000 + (std::process::id() % 4_000) as u16;
            let port = loop {
                let port = first + NEXT.fetch_add(1, Ordering::Relaxed);
                if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
                    break port;
                }
            };
            let config: DaemonConfigSummary = serde_json::from_value(serde_json::json!({
                "display_name": name, "listen_port": port, "udp_port": port,
                "clipboard_enabled": true, "unified_alt_tab": false,
                "network_profile": "Private",
            }))
            .unwrap();
            let identity = DeviceIdentity::load_or_create(&mut InMemorySecretStore::new()).unwrap();
            let local_peer_id = identity.peer_id();
            let state = IpcSnapshotState::new(
                local_peer_id,
                Vec::new(),
                config,
                None,
                true,
                DirectLinkCapability::default(),
                StreamCapabilities {
                    supported: false,
                    hw_encoder: false,
                    encoder_name: String::new(),
                    summary: String::new(),
                },
            );
            let app = Arc::new(App {
                local_peer_id,
                keypair: identity.keypair,
                args: DaemonArgs {
                    display_name: name.into(),
                    listen_port: port,
                    udp_port: port,
                    pair,
                    ephemeral: true,
                    ..DaemonArgs::default()
                },
                config: HybridConfig::default(),
                state: Arc::new(Mutex::new(state)),
                store: Arc::new(Mutex::new(Box::new(InMemorySecretStore::new()))),
                overlay_tx: flume::unbounded().0,
                wifi: wifi(port),
                file_links: FileLinks::default(),
                input: InputHub::new(create_platform_capture),
                window_changes: WindowChanges::default(),
                shutdown_flag: Arc::default(),
                shutdown: Arc::default(),
                paired_unasked: AtomicBool::new(false),
            });
            let serving = Arc::clone(&app);
            let pc = Self {
                app,
                addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
                runs: tokio::spawn(async move { serving.serve_peers().await }),
            };
            pc.until(|_| pc.app.lock().standby_tx.is_some()).await;
            pc
        }

        fn id(&self) -> PeerId {
            self.app.local_peer_id
        }

        async fn connect(&self, to: &Self) {
            let standby = self.app.lock().standby_tx.clone().unwrap();
            standby
                .send(StandbyCommand::Connect(to.addr))
                .await
                .unwrap();
        }

        /// The pairing code on the screen, and whether the user here confirmed it.
        fn prompt(&self) -> Option<(String, bool)> {
            let state = self.app.lock();
            let info = &state.pending_pairing.as_ref()?.info;
            Some((info.tofu_code.clone(), info.confirmed))
        }

        fn answer(&self, yes: bool) {
            let mut state = self.app.lock();
            let prompt = state.pending_pairing.as_mut().unwrap();
            prompt.info.confirmed = yes;
            prompt.answer.take().unwrap().send(yes).unwrap();
        }

        /// Names of the connected PCs, the main one first.
        fn peers(&self) -> Vec<String> {
            let peers = self.app.lock().connected_peers();
            peers.into_iter().map(|p| p.display_name).collect()
        }

        async fn until(&self, done: impl Fn(&Self) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(15);
            while !done(self) {
                let (status, error) = {
                    let state = self.app.lock();
                    (state.connection_status.clone(), state.last_error.clone())
                };
                let peers = self.peers();
                assert!(
                    Instant::now() < deadline,
                    "{} {peers:?}, {status} {error:?}",
                    self.app.args.display_name
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        fn edge_to(&self, peer: &Self) -> Option<ScreenEdge> {
            let peers = self.app.lock().connected_peers();
            peers.iter().find(|p| p.peer_id == peer.id())?.edge
        }

        async fn place(&self, peer: &Self, edge: ScreenEdge) {
            let (session, link) = {
                let state = self.app.lock();
                let link = MonitorLink {
                    source_peer: self.id(),
                    source_monitor_id: "here".into(),
                    source_edge: edge,
                    target_peer: peer.id(),
                    target_monitor_id: "there".into(),
                };
                (state.session_with(peer.id()).unwrap(), link)
            };
            let (reply, done) = oneshot::channel();
            let command = DaemonCommand::SetMonitorLink { link, reply };
            session.send(command).await.unwrap();
            done.await.unwrap();
        }

        async fn stop(self) {
            self.app.shutdown_flag.store(true, Ordering::Release);
            self.app.shutdown.notify_waiters();
            tokio::time::timeout(Duration::from_secs(10), self.runs)
                .await
                .expect("stops in time")
                .unwrap();
            assert!(self.app.lock().connected_peers().is_empty());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pairing_needs_a_yes_on_both_pcs() {
        let a = TestPc::start_with("A", false).await;
        let b = TestPc::start_with("B", false).await;
        let both_ask = async || {
            a.connect(&b).await;
            a.until(|a| a.prompt().is_some()).await;
            b.until(|b| b.prompt().is_some()).await;
            assert_eq!(a.prompt(), b.prompt(), "the same code on both screens");
        };
        let unpaired = || {
            assert!(a.peers().is_empty() && b.peers().is_empty());
            assert!(!a.app.is_paired(b.id()) && !b.app.is_paired(a.id()));
        };

        // Whoever says no, the question goes away on the other PC as well.
        for (no, other) in [(&a, &b), (&b, &a)] {
            both_ask().await;
            no.answer(false);
            no.until(|pc| pc.prompt().is_none()).await;
            other.until(|pc| pc.prompt().is_none()).await;
            unpaired();
        }

        // One yes is not enough, whichever side it comes from.
        for (first, second) in [(&a, &b), (&b, &a)] {
            both_ask().await;
            first.answer(true);
            tokio::time::sleep(Duration::from_millis(500)).await;
            unpaired();
            second.answer(false);
            first.until(|pc| pc.prompt().is_none()).await;
            unpaired();
        }

        both_ask().await;
        a.answer(true);
        b.answer(true);
        a.until(|a| a.peers() == ["B"]).await;
        b.until(|b| b.peers() == ["A"]).await;
        assert!(a.prompt().is_none() && b.prompt().is_none());
        for pc in [a, b] {
            pc.stop().await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pairing_without_asking_lets_only_the_first_pc_in() {
        let a = TestPc::start("A").await;
        let b = TestPc::start("B").await;
        let c = TestPc::start("C").await;
        b.connect(&a).await;
        a.until(|a| a.peers() == ["B"]).await;
        c.connect(&a).await;
        a.until(|a| a.prompt().is_some()).await;
        assert_eq!(a.peers(), ["B"]);
        for pc in [a, b, c] {
            pc.stop().await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn one_pc_serves_several_others_at_once() {
        let a = TestPc::start("A").await;
        let b = TestPc::start("B").await;
        let c = TestPc::start("C").await;
        // One dialed by A and one that dials A.
        a.connect(&b).await;
        a.until(|a| a.peers() == ["B"]).await;
        c.connect(&a).await;
        a.until(|a| a.peers() == ["B", "C"]).await;
        c.until(|c| c.peers() == ["A"]).await;

        // The second one put at an edge gets it, and the first one moves.
        a.place(&b, ScreenEdge::Right).await;
        a.until(|a| a.edge_to(&b) == Some(ScreenEdge::Right)).await;
        a.place(&c, ScreenEdge::Right).await;
        a.until(|a| a.edge_to(&b) == Some(ScreenEdge::Left)).await;
        assert_eq!(a.edge_to(&c), Some(ScreenEdge::Right));
        b.until(|b| b.edge_to(&a) == Some(ScreenEdge::Right)).await;

        // Trying another PC in vain leaves the status alone.
        a.app.lock().connection_status = "Ready. Connection timed out.".into();
        let status = build_setup_state(&a.app.lock(), &InMemorySecretStore::new());
        assert_eq!(status.connection_status, "Connected to B, C");
        assert_eq!(status.connected_peer.map(|p| p.peer_id), Some(b.id()));
        assert_eq!(status.links.len(), 4, "there and back for both");

        // Both told how to wake them.
        let own = kvm_discovery::wake::own_adapters();
        for pc in [&b, &c] {
            a.until(|a| a.app.lock().peers.wake_adapters(pc.id()) == own)
                .await;
        }
        let nobody = PeerId::from_bytes([7; 32]);
        assert!(wake_peer(&a.app.state, nobody).await.is_err());

        // A setting reaches every session.
        tell_sessions(&a.app.state, |reply| DaemonCommand::SetCursorLocked {
            locked: true,
            reply,
        })
        .await;
        let other = Arc::clone(&a.app.lock().others[0]);
        for state in [&a.app.state, &other] {
            assert!(state.lock().unwrap().config.cursor_locked);
        }

        // Sharing the microphone needs one here and the driver on one of the others.
        let share = Options {
            send_microphone: true,
            ..Options::default()
        };
        let has = |microphone| LocalDevices {
            microphone: LocalMicrophone::Found("Headset".into()),
            drivers: DeviceDrivers {
                microphone,
                gamepad: false,
            },
            ..LocalDevices::default()
        };
        for (pc, driver) in [(&a, false), (&b, false), (&c, false)] {
            let mut state = pc.app.lock();
            state.local_devices = has(driver);
            state.local_devices_known = true;
        }
        let drivers = |a: &TestPc| -> Vec<_> {
            let peers = a.app.lock().connected_peers();
            peers
                .iter()
                .map(|p| p.drivers.map(|d| d.microphone))
                .collect()
        };
        a.until(|a| drivers(a) == [Some(false), Some(false)]).await;
        let refused = options_refusal(&a.app.lock(), &share).unwrap();
        assert!(refused.contains("B: VB-CABLE is missing"), "{refused}");
        // C, which is not the main one, gets the driver.
        c.app.lock().local_devices = has(true);
        a.until(|a| drivers(a) == [Some(false), Some(true)]).await;
        assert_eq!(options_refusal(&a.app.lock(), &share), None);

        // The user disconnects the main one. The other takes its place and nobody comes back.
        let session = {
            let mut state = a.app.lock();
            state.peers.forget(b.id());
            state.session_with(b.id()).unwrap()
        };
        session.send(DaemonCommand::Disconnect).await.unwrap();
        a.until(|a| a.peers() == ["C"] && a.app.lock().others.is_empty())
            .await;
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(b.peers().is_empty());
        assert_eq!(a.peers(), ["C"]);
        for pc in [a, b, c] {
            pc.stop().await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_pc_that_dropped_out_is_dialed_again_and_keeps_its_place() {
        let a = TestPc::start("A").await;
        let b = TestPc::start("B").await;
        let c = TestPc::start("C").await;
        a.connect(&b).await;
        a.until(|a| a.peers() == ["B"]).await;
        a.connect(&c).await;
        a.until(|a| a.peers() == ["B", "C"]).await;
        // B's app stops without a goodbye from its user, and starts again.
        b.app.shutdown_flag.store(true, Ordering::Release);
        a.until(|a| a.peers() == ["C"]).await;
        assert!(
            !a.app.lock().others.is_empty(),
            "the main place is kept for B"
        );
        b.app.shutdown_flag.store(false, Ordering::Release);
        let b = {
            tokio::time::timeout(Duration::from_secs(10), b.runs)
                .await
                .unwrap()
                .unwrap();
            let serving = Arc::clone(&b.app);
            TestPc {
                runs: tokio::spawn(async move { serving.serve_peers().await }),
                ..b
            }
        };
        a.until(|a| a.peers() == ["B", "C"]).await;
        for pc in [a, b, c] {
            pc.stop().await;
        }
    }

    /// Wi-Fi that both PCs of a test share. A direct link is the loopback here.
    #[derive(Clone, Default)]
    struct Air(Arc<Mutex<AirState>>);

    #[derive(Default)]
    struct AirState {
        /// Name and password of the open network.
        network: Option<(String, String)>,
        joined: bool,
        /// Makes the firewall of the PC with this port refuse everybody.
        guarded: Option<u16>,
        /// Joining never comes to an end.
        endless: bool,
        steps: Vec<(u16, &'static str)>,
    }

    struct AirWifi {
        air: Air,
        port: u16,
        free: bool,
    }

    impl AirWifi {
        async fn step(&self, step: LinkStep) -> LinkAnswer {
            let own = Ipv4Addr::LOCALHOST;
            let note = |what| self.air.0.lock().unwrap().steps.push((self.port, what));
            match step {
                LinkStep::Look => LinkAnswer::Wifi {
                    free: self.free,
                    device_name: self.port.to_string(),
                    port: self.port,
                },
                LinkStep::OpenNetwork { name, password } => {
                    note("open");
                    self.air.0.lock().unwrap().network = Some((name, password));
                    LinkAnswer::Done
                }
                LinkStep::JoinNetwork { name, password } => {
                    note("join");
                    if self.air.0.lock().unwrap().endless {
                        std::future::pending::<()>().await;
                    }
                    let mut air = self.air.0.lock().unwrap();
                    air.joined = air.network == Some((name, password));
                    if air.joined {
                        LinkAnswer::Linked { own, peer: own }
                    } else {
                        LinkAnswer::Failed("there is no such network.".into())
                    }
                }
                LinkStep::BeFound { .. } => LinkAnswer::Done,
                LinkStep::Find { .. } => LinkAnswer::Failed("it found nothing.".into()),
                LinkStep::Reach { to, .. } => {
                    if self.air.0.lock().unwrap().guarded == Some(to.port()) {
                        return LinkAnswer::Failed("no answer".into());
                    }
                    match TcpStream::connect(to).await {
                        Ok(_) => LinkAnswer::Done,
                        Err(err) => LinkAnswer::Failed(err.to_string()),
                    }
                }
                LinkStep::Switch { .. } => LinkAnswer::Failed("not for the card".into()),
                LinkStep::Stop { .. } => {
                    let mut air = self.air.0.lock().unwrap();
                    air.network = None;
                    air.joined = false;
                    LinkAnswer::Done
                }
            }
        }
    }

    impl Radio for AirWifi {
        fn run(&self, step: LinkStep) -> crate::p2p::setup::Answer<'_> {
            Box::pin(self.step(step))
        }
    }

    impl Air {
        async fn pc(&self, name: &str, free: bool) -> TestPc {
            let air = self.clone();
            TestPc::start_on(name, true, move |port| {
                Arc::new(AirWifi { air, port, free })
            })
            .await
        }

        /// Two PCs that are connected over the LAN. Only the Wi-Fi of the second one is free.
        async fn two_pcs(&self) -> (TestPc, TestPc) {
            let (a, b) = (self.pc("A", false).await, self.pc("B", true).await);
            a.connect(&b).await;
            for (pc, other) in [(&a, "B"), (&b, "A")] {
                pc.until(|pc| pc.peers() == [other]).await;
            }
            (a, b)
        }
    }

    impl TestPc {
        async fn direct_wifi(&self, enabled: bool) {
            let session = self.app.lock().cmd_tx.clone().unwrap();
            let command = DaemonCommand::SetDirectP2p { enabled };
            session.send(command).await.unwrap();
        }

        fn is_direct(&self) -> bool {
            let state = self.app.lock();
            state.config.p2p_active && state.connection_status.ends_with("(Direct P2P)")
        }

        /// Connected over the LAN, with no direct link on the way.
        fn is_on_lan(&self) -> bool {
            let state = self.app.lock();
            !state.config.p2p_active
                && !state.config.p2p_enabled
                && !state.p2p_connecting
                && state.connection_status.starts_with("Connected to ")
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_direct_link_takes_over_from_the_lan_and_gives_it_back() {
        // Either PC can turn it on, and either firewall can be the one that lets nobody in.
        for (on_a, guard_a) in [(true, true), (true, false), (false, true), (false, false)] {
            let air = Air::default();
            let (a, b) = air.two_pcs().await;
            let guarded = if guard_a { &a } else { &b };
            air.0.lock().unwrap().guarded = Some(guarded.app.args.listen_port);
            let (on, off) = if on_a { (&a, &b) } else { (&b, &a) };
            on.direct_wifi(true).await;
            for pc in [&a, &b] {
                pc.until(TestPc::is_direct).await;
                assert_eq!(pc.app.lock().last_error, None, "no trouble to show");
            }
            assert!(air.0.lock().unwrap().joined);
            assert_eq!(
                air.0.lock().unwrap().steps,
                [
                    (a.app.args.listen_port, "open"),
                    (b.app.args.listen_port, "join")
                ],
                "the PC with free Wi-Fi joins"
            );

            air.0.lock().unwrap().guarded = None;
            off.direct_wifi(false).await;
            for pc in [&a, &b] {
                pc.until(TestPc::is_on_lan).await;
            }
            assert!(air.0.lock().unwrap().network.is_none());
            for pc in [a, b] {
                pc.stop().await;
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_direct_link_that_does_not_work_leaves_the_session_alone() {
        let air = Air::default();
        let (a, b) = (air.pc("A", false).await, air.pc("B", false).await);
        a.connect(&b).await;
        a.until(|a| a.peers() == ["B"]).await;
        let session = a.app.lock().cmd_tx.clone().unwrap();
        a.direct_wifi(true).await;
        a.until(|a| a.app.lock().last_error.is_some()).await;
        for pc in [&a, &b] {
            pc.until(TestPc::is_on_lan).await;
        }
        let same = a.app.lock().cmd_tx.clone().unwrap().same_channel(&session);
        assert!(same, "still the first session");
        for pc in [a, b] {
            pc.stop().await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_direct_link_can_be_cancelled_on_either_pc() {
        for cancel_on_a in [true, false] {
            let air = Air::default();
            air.0.lock().unwrap().endless = true;
            let (a, b) = air.two_pcs().await;
            a.direct_wifi(true).await;
            b.until(|b| b.app.lock().p2p_connecting).await;
            a.until(|_| air.0.lock().unwrap().steps.len() == 2).await;
            a.until(|a| a.app.lock().p2p_status_text.contains("Try 1 of 3"))
                .await;
            let on = if cancel_on_a { &a } else { &b };
            on.direct_wifi(false).await;
            for pc in [&a, &b] {
                pc.until(TestPc::is_on_lan).await;
            }
            assert!(air.0.lock().unwrap().network.is_none());
            let told = a.app.lock().last_error.is_some();
            assert_eq!(
                told, !cancel_on_a,
                "who started hears that the other ended it"
            );
            for pc in [a, b] {
                pc.stop().await;
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_connection_lost_while_a_direct_link_is_set_up_closes_the_network() {
        let air = Air::default();
        air.0.lock().unwrap().endless = true;
        let (a, b) = air.two_pcs().await;
        a.direct_wifi(true).await;
        a.until(|_| air.0.lock().unwrap().steps.len() == 2).await;
        assert!(air.0.lock().unwrap().network.is_some());
        b.stop().await;
        a.until(|a| a.peers().is_empty()).await;
        a.until(|_| air.0.lock().unwrap().network.is_none()).await;
        assert!(!a.app.lock().p2p_connecting);
        a.stop().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn both_pcs_can_turn_a_direct_link_on_at_once() {
        let air = Air::default();
        let (a, b) = air.two_pcs().await;
        tokio::join!(a.direct_wifi(true), b.direct_wifi(true));
        for pc in [&a, &b] {
            pc.until(TestPc::is_direct).await;
        }
        for pc in [a, b] {
            pc.stop().await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_direct_link_that_breaks_brings_the_lan_back() {
        let air = Air::default();
        let (a, b) = air.two_pcs().await;
        a.direct_wifi(true).await;
        for pc in [&a, &b] {
            pc.until(TestPc::is_direct).await;
        }
        // The connection ends without a word from a user.
        b.app.shutdown_flag.store(true, Ordering::Release);
        a.until(|a| a.peers().is_empty()).await;
        assert!(!a.app.lock().config.p2p_active);
        b.app.shutdown_flag.store(false, Ordering::Release);
        tokio::time::timeout(Duration::from_secs(10), b.runs)
            .await
            .unwrap()
            .unwrap();
        let serving = Arc::clone(&b.app);
        let b = TestPc {
            runs: tokio::spawn(async move { serving.serve_peers().await }),
            ..b
        };
        for pc in [&a, &b] {
            pc.until(TestPc::is_on_lan).await;
        }
        for pc in [a, b] {
            pc.stop().await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_busy_port_is_used_as_soon_as_it_is_free() {
        let a = TestPc::start("A").await;
        a.app.shutdown_flag.store(true, Ordering::Release);
        let b = TestPc::start("B").await;
        a.runs.await.unwrap();
        a.app.shutdown_flag.store(false, Ordering::Release);
        a.app.lock().standby_tx = None;

        let other_program = std::net::TcpListener::bind(a.addr).unwrap();
        let serving = Arc::clone(&a.app);
        let a = TestPc {
            app: a.app,
            addr: a.addr,
            runs: tokio::spawn(async move { serving.serve_peers().await }),
        };
        a.until(|a| a.app.lock().last_error.is_some()).await;
        drop(other_program);
        a.until(|a| a.app.lock().standby_tx.is_some()).await;
        assert_eq!(a.app.lock().last_error, None);
        b.connect(&a).await;
        b.until(|b| b.peers() == ["A"]).await;
        for pc in [a, b] {
            pc.stop().await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_pcs_that_dial_each_other_keep_one_session() {
        for _ in 0..5 {
            let a = TestPc::start("A").await;
            let b = TestPc::start("B").await;
            tokio::join!(a.connect(&b), b.connect(&a));
            a.until(|a| a.peers() == ["B"]).await;
            b.until(|b| b.peers() == ["A"]).await;
            tokio::time::sleep(Duration::from_millis(1500)).await;
            a.until(|a| a.peers() == ["B"]).await;
            b.until(|b| b.peers() == ["A"]).await;
            // The one that is left works in both directions.
            a.place(&b, ScreenEdge::Top).await;
            b.until(|b| b.edge_to(&a) == Some(ScreenEdge::Bottom)).await;
            for pc in [a, b] {
                pc.stop().await;
            }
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
        for only_ipv6 in ["fe80::1c34:3046:753c:14a6", "[fe80::1]:24800", "::1"] {
            let refused = parse_peer_endpoint(only_ipv6, 24800).unwrap_err();
            assert!(refused.contains("IPv4"), "{refused}");
        }
    }

    #[test]
    fn a_failed_connection_says_what_to_check() {
        let addr = "192.168.1.50:24800".parse().unwrap();
        let failed =
            |kind: std::io::ErrorKind| connect_failure(addr, &TransportError::Io(kind.into()));
        assert!(failed(std::io::ErrorKind::TimedOut).starts_with("No answer from 192.168.1.50"));
        assert!(failed(std::io::ErrorKind::ConnectionRefused).contains("may not be running"));
        let refused = connect_failure(addr, &TransportError::Refused("codes differ".into()));
        assert_eq!(
            refused,
            "Connect to 192.168.1.50:24800 failed: codes differ"
        );
    }
}
