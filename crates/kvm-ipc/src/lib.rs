pub mod transport;

use kvm_core::{PeerId, WindowId, WindowInfo};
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

/// Commands issued by `yestkvm-ui` or `yestkvm-cli` to `yestkvm-daemon`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum IpcRequest {
    Ping,
    GetStatus,
    ListWindows {
        filter: String,
    },
    FocusWindow {
        peer_id: PeerId,
        window_id: WindowId,
    },
    ListPeers,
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
    Windows(Vec<WindowInfo>),
    FocusOutcome(FocusOutcome),
    Peers(Vec<PeerSummary>),
    Icon {
        hash: [u8; 32],
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    OverlayEvent(OverlayIpcEvent),
    Error(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_messages_roundtrip_json() {
        let req = IpcRequest::ListWindows {
            filter: "rust".into(),
        };
        let json = serde_json::to_string(&req).unwrap();
        let decoded: IpcRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, req);

        let resp = IpcResponse::Pong {
            version: "0.1.0".into(),
        };
        let resp_json = serde_json::to_string(&resp).unwrap();
        let decoded_resp: IpcResponse = serde_json::from_str(&resp_json).unwrap();
        assert_eq!(decoded_resp, resp);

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
