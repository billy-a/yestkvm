pub mod sharing;
pub mod transport;

use kvm_core::{
    DeviceDrivers, DisplayOutputInfo, MonitorLink, MonitorRect, Options, PeerProblem, VddState,
    WindowId, WindowInfo,
};
pub use kvm_core::{PeerId, ScreenEdge};
use kvm_proto::FocusOutcome;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use sharing::{Check, LocalDevices, LocalMicrophone, Sharing};
pub use transport::{IpcClient, IpcServer, IpcStream};

/// Default local IPC endpoint between `yestkvm-daemon` and `yestkvm-ui` / `yestkvm-cli`.
#[cfg(windows)]
pub const DEFAULT_IPC_ENDPOINT: &str = r"\\.\pipe\yestkvm-daemon";

/// Default local IPC endpoint on Unix/macOS.
#[cfg(not(windows))]
pub const DEFAULT_IPC_ENDPOINT: &str = "/tmp/yestkvm-daemon.sock";

/// Errors returned by local IPC framing and Named Pipe / Unix socket transport.
#[derive(Debug, Error)]
pub enum IpcError {
    #[error("IPC I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("IPC serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("IPC frame exceeded maximum size ({0} bytes)")]
    FrameTooLarge(usize),
    #[error("IPC connection closed")]
    Closed,
}

/// Overlay-ready window item carried over local IPC.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OverlayWindowItem {
    pub peer_id: PeerId,
    pub peer_name: String,
    pub window_id: WindowId,
    pub app_name: String,
    pub title: String,
    pub icon_hash: Option<[u8; 32]>,
    #[serde(default)]
    pub thumbnail_hash: Option<[u8; 32]>,
    pub is_elevated: bool,
    /// Name of the PC that runs the app, when this window only shows its stream.
    #[serde(default)]
    pub streamed_from: Option<String>,
}

impl From<&WindowInfo> for OverlayWindowItem {
    fn from(info: &WindowInfo) -> Self {
        Self {
            peer_id: info.peer_id,
            peer_name: info.peer_name.clone(),
            window_id: info.window_id,
            app_name: info.app_name.clone(),
            title: info.title.clone(),
            icon_hash: info.icon_hash,
            thumbnail_hash: info.thumbnail_hash,
            is_elevated: info.is_elevated,
            streamed_from: None,
        }
    }
}

/// Fills in which PC each streamed window comes from. `streamed` lists windows of `local`.
pub fn mark_streamed(
    items: &mut [OverlayWindowItem],
    local: PeerId,
    streamed: &[(WindowId, String)],
) {
    for item in items.iter_mut().filter(|i| i.peer_id == local) {
        item.streamed_from = streamed
            .iter()
            .find(|(id, _)| *id == item.window_id)
            .map(|(_, pc)| pc.clone());
    }
}

/// Push events sent by `yestkvm-daemon` to subscribed `yestkvm-ui` overlay clients.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum OverlayIpcEvent {
    Show {
        query: String,
        selected_index: usize,
        entries: Vec<OverlayWindowItem>,
    },
    Update {
        query: String,
        selected_index: usize,
        entries: Vec<OverlayWindowItem>,
    },
    IconLoaded {
        hash: [u8; 32],
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    ShowSettings,
    Hide,
}

const fn default_sensitivity_pct() -> u16 {
    100
}

/// Snapshot of active daemon runtime settings for tray/settings UI and CLI.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DaemonConfigSummary {
    pub display_name: String,
    pub listen_port: u16,
    pub udp_port: u16,
    pub clipboard_enabled: bool,
    pub unified_alt_tab: bool,
    pub network_profile: String,
    #[serde(default)]
    pub dpi_scaling_enabled: bool,
    #[serde(default = "default_sensitivity_pct")]
    pub mouse_sensitivity_pct: u16,
    #[serde(default)]
    pub cursor_locked: bool,
    #[serde(default)]
    pub p2p_enabled: bool,
    #[serde(default)]
    pub p2p_active: bool,
    #[serde(default)]
    pub window_streaming_enabled: bool,
    #[serde(default)]
    pub drag_to_stream_enabled: bool,
    #[serde(default)]
    pub stream_quality_preset: String,
    #[serde(default)]
    pub options: Options,
}

/// Live summary of an active outbound or inbound streamed window.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ActiveStreamIpcItem {
    pub stream_id: u64,
    pub window_id: WindowId,
    pub title: String,
    pub app_name: String,
    pub outbound: bool,
    pub width: u32,
    pub height: u32,
    pub fps: u16,
    pub codec_name: String,
    pub game_mouse_locked: bool,
    #[serde(default)]
    pub is_display: bool,
}

/// Monitor rectangle owned by a specific peer.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PeerMonitorItem {
    pub peer_id: PeerId,
    pub monitor: MonitorRect,
}

/// Peer discovered automatically over mDNS (`_yestkvm._tcp.local.`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DiscoveredPeerItem {
    pub peer_id: PeerId,
    pub display_name: String,
    pub endpoint: String,
}

/// Active 6-digit Trust-On-First-Use verification state shown in the Setup UI.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PendingPairingInfo {
    pub peer_id: PeerId,
    pub display_name: String,
    pub tofu_code: String,
    pub incoming: bool,
    /// The user here said that the codes match, and the other PC has not answered yet.
    #[serde(default)]
    pub confirmed: bool,
}

/// Live network, input, clipboard, and cache diagnostics reported to the Setup UI.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DiagnosticsSnapshot {
    pub rtt_us: u64,
    pub rtt_min_us: u64,
    pub rtt_avg_us: u64,
    pub jitter_us: u64,
    pub udp_tx_packets: u64,
    pub udp_rx_packets: u64,
    pub udp_dropped_packets: u64,
    pub tcp_tx_messages: u64,
    pub tcp_rx_messages: u64,
    pub uptime_secs: u64,
    pub remote_endpoint: String,
    pub input_state: String,
    pub network_quality: String,
    pub clipboard_tx_count: u64,
    pub clipboard_rx_count: u64,
    pub clipboard_last_event: String,
    pub tracked_windows: usize,
    pub cached_icons: usize,
    pub cached_thumbnails: usize,
}

/// Comprehensive setup & connection snapshot returned to the GUI Setup Center.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SetupStateSnapshot {
    pub local_peer_id: PeerId,
    pub display_name: String,
    pub local_addresses: Vec<String>,
    pub listen_port: u16,
    pub udp_port: u16,
    pub network_profile: String,
    pub clipboard_enabled: bool,
    pub unified_alt_tab: bool,
    #[serde(default)]
    pub dpi_scaling_enabled: bool,
    #[serde(default = "default_sensitivity_pct")]
    pub mouse_sensitivity_pct: u16,
    #[serde(default)]
    pub cursor_locked: bool,
    pub connection_status: String,
    pub connected_peer: Option<PeerSummary>,
    #[serde(default)]
    pub connected_peers: Vec<ConnectedPeer>,
    #[serde(default)]
    pub local_devices: LocalDevices,
    pub pending_pairing: Option<PendingPairingInfo>,
    pub discovered_peers: Vec<DiscoveredPeerItem>,
    pub paired_peers: Vec<PeerSummary>,
    pub monitors: Vec<PeerMonitorItem>,
    pub links: Vec<MonitorLink>,
    pub last_error: Option<String>,
    #[serde(default)]
    pub diagnostics: DiagnosticsSnapshot,
    #[serde(default)]
    pub p2p_local_supported: bool,
    #[serde(default)]
    pub p2p_remote_supported: bool,
    #[serde(default)]
    pub p2p_enabled: bool,
    #[serde(default)]
    pub p2p_active: bool,
    #[serde(default)]
    pub p2p_connecting: bool,
    #[serde(default)]
    pub p2p_status_text: String,
    #[serde(default)]
    pub window_streaming_enabled: bool,
    #[serde(default)]
    pub drag_to_stream_enabled: bool,
    #[serde(default)]
    pub stream_quality_preset: String,
    #[serde(default)]
    pub stream_capability_text: String,
    #[serde(default)]
    pub stream_hw_encoder: bool,
    #[serde(default)]
    pub active_streams: Vec<ActiveStreamIpcItem>,
    #[serde(default)]
    pub vdd_installed: bool,
    #[serde(default)]
    pub vdd_status_text: String,
    #[serde(default)]
    pub vdd_state: VddState,
    #[serde(default)]
    pub display_outputs: Vec<DisplayOutputInfo>,
    #[serde(default)]
    pub options: Options,
}

/// Commands issued by `yestkvm-ui` or `yestkvm-cli` to `yestkvm-daemon`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum IpcRequest {
    Ping,
    /// Windows on this PC that show an app of the other PC.
    ListStreamedWindows,
    GetStatus,
    GetConfig,
    GetSetupState,
    ProbeLatency,
    PanicReclaim,
    ShowMainWindow,
    SetClipboardEnabled {
        enabled: bool,
    },
    SetUnifiedAltTab {
        enabled: bool,
    },
    SetMouseScale {
        dpi_scaling_enabled: bool,
        sensitivity_pct: u16,
    },
    SetCursorLocked {
        locked: bool,
    },
    SetOptions(Options),
    SetDirectP2p {
        enabled: bool,
    },
    ScanDirectLink,
    /// With `hold` nothing uses the microphone and gamepad drivers, so one can be removed. Without
    /// it other PCs are told that they can send their microphone and gamepads again.
    HoldDrivers {
        hold: bool,
    },
    SetWindowStreaming {
        enabled: bool,
        drag_to_stream: bool,
        quality_preset: String,
    },
    StartWindowStream {
        window_id: WindowId,
    },
    /// Open a window of the connected PC on this PC.
    OpenPeerWindow {
        window_id: WindowId,
    },
    StartDisplayStream {
        monitor_id: String,
    },
    RefreshDisplayOutputs,
    /// Extend onto the virtual monitor and stream it to the connected PC.
    ExtendVirtualDisplay,
    /// Stop the virtual-monitor stream, bring its windows back, and detach it.
    DetachVirtualDisplay,
    StopWindowStream {
        stream_id: Option<u64>,
    },
    Shutdown,
    ListWindows {
        filter: String,
    },
    FocusWindow {
        peer_id: PeerId,
        window_id: WindowId,
    },
    ListPeers,
    ListMonitors,
    SetMonitorLink {
        source_peer: PeerId,
        source_monitor_id: String,
        source_edge: ScreenEdge,
        target_peer: PeerId,
        target_monitor_id: String,
    },
    ConnectPeer {
        endpoint: String,
    },
    /// From one PC, or from all of them.
    DisconnectPeer {
        peer_id: Option<PeerId>,
    },
    RespondPairing {
        peer_id: PeerId,
        approve: bool,
    },
    AddManualPeer {
        endpoint: String,
    },
    UnpairPeer {
        peer_id: PeerId,
    },
    /// Start a paired PC that is asleep.
    WakePeer {
        peer_id: PeerId,
    },
    GetIcon {
        hash: [u8; 32],
    },
    SubscribeOverlay,
}

/// Summary of a known peer for UI/CLI status views.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PeerSummary {
    pub peer_id: PeerId,
    pub display_name: String,
    pub connected: bool,
    /// Whether it can be woken over the network. `None` when it never said how.
    #[serde(default)]
    pub can_wake: Option<bool>,
}

/// A PC with a running session.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ConnectedPeer {
    pub peer_id: PeerId,
    pub display_name: String,
    /// Edge of this PC's screen that leads to it.
    pub edge: Option<ScreenEdge>,
    /// It has what only one PC can have at a time: streaming, Alt+Tab over both, Wi-Fi Direct.
    pub main: bool,
    /// The mouse and keyboard are there.
    pub controlled: bool,
    /// What it said about its drivers. Versions up to 0.1.0-beta.19 say nothing.
    #[serde(default)]
    pub drivers: Option<DeviceDrivers>,
    #[serde(default)]
    pub problem: Option<PeerProblem>,
}

/// Responses returned by `yestkvm-daemon` over local IPC.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum IpcResponse {
    Pong {
        version: String,
    },
    Status {
        active_peer: Option<PeerId>,
        peer_count: usize,
        window_count: usize,
    },
    Config(DaemonConfigSummary),
    SetupState(Box<SetupStateSnapshot>),
    Windows(Vec<WindowInfo>),
    /// Each window with the name of the PC that runs the app.
    StreamedWindows {
        local_peer_id: PeerId,
        windows: Vec<(WindowId, String)>,
    },
    FocusOutcome(FocusOutcome),
    Peers(Vec<PeerSummary>),
    Monitors {
        monitors: Vec<PeerMonitorItem>,
        links: Vec<MonitorLink>,
    },
    Icon {
        hash: [u8; 32],
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    Ok {
        message: String,
    },
    OverlayEvent(OverlayIpcEvent),
    Error(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_core::DpiScale;

    #[test]
    fn ipc_messages_roundtrip_json() {
        let req = IpcRequest::ListWindows {
            filter: "rust".into(),
        };
        let json = serde_json::to_string(&req).unwrap();
        let decoded: IpcRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, req);

        let link_req = IpcRequest::SetMonitorLink {
            source_peer: PeerId::from_bytes([1u8; 32]),
            source_monitor_id: "DISPLAY1".into(),
            source_edge: ScreenEdge::Right,
            target_peer: PeerId::from_bytes([2u8; 32]),
            target_monitor_id: "DISPLAY2".into(),
        };
        assert_eq!(
            serde_json::from_str::<IpcRequest>(&serde_json::to_string(&link_req).unwrap()).unwrap(),
            link_req
        );

        let resp = IpcResponse::Pong {
            version: "0.1.0".into(),
        };
        let resp_json = serde_json::to_string(&resp).unwrap();
        let decoded_resp: IpcResponse = serde_json::from_str(&resp_json).unwrap();
        assert_eq!(decoded_resp, resp);

        let mon_resp = IpcResponse::Monitors {
            monitors: vec![PeerMonitorItem {
                peer_id: PeerId::from_bytes([1u8; 32]),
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
        };
        assert_eq!(
            serde_json::from_str::<IpcResponse>(&serde_json::to_string(&mon_resp).unwrap())
                .unwrap(),
            mon_resp
        );

        let ev = IpcResponse::OverlayEvent(OverlayIpcEvent::Show {
            query: "pr".into(),
            selected_index: 1,
            entries: vec![],
        });
        let ev_json = serde_json::to_string(&ev).unwrap();
        let decoded_ev: IpcResponse = serde_json::from_str(&ev_json).unwrap();
        assert_eq!(decoded_ev, ev);

        let setup_reqs = [
            IpcRequest::GetSetupState,
            IpcRequest::ProbeLatency,
            IpcRequest::PanicReclaim,
            IpcRequest::ShowMainWindow,
            IpcRequest::SetUnifiedAltTab { enabled: false },
            IpcRequest::SetMouseScale {
                dpi_scaling_enabled: false,
                sensitivity_pct: 75,
            },
            IpcRequest::SetCursorLocked { locked: true },
            IpcRequest::SetDirectP2p { enabled: true },
            IpcRequest::ScanDirectLink,
            IpcRequest::SetWindowStreaming {
                enabled: true,
                drag_to_stream: true,
                quality_preset: "balanced".into(),
            },
            IpcRequest::StartWindowStream {
                window_id: WindowId(7),
            },
            IpcRequest::StartDisplayStream {
                monitor_id: r"\\.\DISPLAY2".into(),
            },
            IpcRequest::RefreshDisplayOutputs,
            IpcRequest::StopWindowStream { stream_id: Some(1) },
            IpcRequest::Shutdown,
            IpcRequest::ConnectPeer {
                endpoint: "192.168.1.50:24800".into(),
            },
            IpcRequest::DisconnectPeer { peer_id: None },
            IpcRequest::SetOptions(Options {
                switch_hotkey: Some("Ctrl+Alt+S".parse().unwrap()),
                ..Options::default()
            }),
            IpcRequest::RespondPairing {
                peer_id: PeerId::from_bytes([3u8; 32]),
                approve: true,
            },
        ];
        for r in setup_reqs {
            let s = serde_json::to_string(&r).unwrap();
            assert_eq!(serde_json::from_str::<IpcRequest>(&s).unwrap(), r);
        }

        let setup_resp = IpcResponse::SetupState(Box::new(SetupStateSnapshot {
            local_peer_id: PeerId::from_bytes([1u8; 32]),
            display_name: "DESKTOP-A".into(),
            local_addresses: vec!["192.168.1.10".into()],
            listen_port: 24800,
            udp_port: 24801,
            network_profile: "Private".into(),
            clipboard_enabled: true,
            unified_alt_tab: false,
            dpi_scaling_enabled: false,
            mouse_sensitivity_pct: 100,
            cursor_locked: false,
            connection_status: "Ready".into(),
            connected_peer: None,
            connected_peers: Vec::new(),
            local_devices: LocalDevices::default(),
            pending_pairing: Some(PendingPairingInfo {
                peer_id: PeerId::from_bytes([2u8; 32]),
                display_name: "LAPTOP-B".into(),
                tofu_code: "123-456".into(),
                incoming: true,
                confirmed: false,
            }),
            discovered_peers: vec![DiscoveredPeerItem {
                peer_id: PeerId::from_bytes([2u8; 32]),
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
            stream_capability_text: String::new(),
            stream_hw_encoder: false,
            active_streams: vec![],
            vdd_installed: false,
            vdd_status_text: String::new(),
            vdd_state: VddState::Detached,
            display_outputs: vec![DisplayOutputInfo {
                monitor_id: r"\\.\DISPLAY1".into(),
                adapter_name: "AMD Radeon".into(),
                x: 0,
                y: 0,
                width: 2560,
                height: 1600,
                dpi_scale: 150,
                is_primary: true,
                is_virtual: false,
                friendly_name: "VDD by MTT".into(),
                device_path: String::new(),
                refresh_hz: 60,
            }],
            options: Options::default(),
        }));
        assert_eq!(
            serde_json::from_str::<IpcResponse>(&serde_json::to_string(&setup_resp).unwrap())
                .unwrap(),
            setup_resp
        );
    }
}
