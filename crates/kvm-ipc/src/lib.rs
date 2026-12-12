use kvm_core::{PeerId, WindowId, WindowInfo};
use kvm_proto::FocusOutcome;
use serde::{Deserialize, Serialize};

/// Default local IPC endpoint between `yestkvm-daemon` and `yestkvm-ui` / `yestkvm-cli`.
#[cfg(windows)]
pub const DEFAULT_IPC_ENDPOINT: &str = r"\\.\pipe\yestkvm-daemon";

/// Default local IPC endpoint on Unix/macOS.
#[cfg(not(windows))]
pub const DEFAULT_IPC_ENDPOINT: &str = "/tmp/yestkvm-daemon.sock";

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
    }
}
