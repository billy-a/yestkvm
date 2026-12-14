pub mod transport;

use kvm_core::{MonitorLink, MonitorRect, WindowId, WindowInfo};
pub use kvm_core::{PeerId, ScreenEdge};
use kvm_proto::FocusOutcome;
use serde::{Deserialize, Serialize};
use thiserror::Error;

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
    pub is_elevated: bool,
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
            is_elevated: info.is_elevated,
        }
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
    Hide,
}

/// Snapshot of active daemon runtime settings for tray/settings UI and CLI.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DaemonConfigSummary {
    pub display_name: String,
    pub listen_port: u16,
    pub udp_port: u16,
    pub clipboard_enabled: bool,
    pub network_profile: String,
}

/// Monitor rectangle owned by a specific peer.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PeerMonitorItem {
    pub peer_id: PeerId,
    pub monitor: MonitorRect,
}

/// Commands issued by `yestkvm-ui` or `yestkvm-cli` to `yestkvm-daemon`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum IpcRequest {
    Ping,
    GetStatus,
    GetConfig,
    SetClipboardEnabled {
        enabled: bool,
    },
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
    AddManualPeer {
        endpoint: String,
    },
    UnpairPeer {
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
    Windows(Vec<WindowInfo>),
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
    }
}
