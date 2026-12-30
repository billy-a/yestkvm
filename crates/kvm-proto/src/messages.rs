use kvm_core::{
    DeviceDrivers, MonitorLink, MonitorRect, PadState, PeerId, ScreenEdge, StreamCursor,
    StreamInputEvent, StreamSpawnMode, StreamTarget, WakeAdapter, WindowId, WindowInfo,
};
use serde::{Deserialize, Serialize};
use std::net::{Ipv4Addr, SocketAddrV4};
use thiserror::Error;

/// Wire protocol version exchanged in the 2-byte TCP handshake preamble.
pub const PROTOCOL_VERSION: u8 = 1;

/// Handshake preamble mode byte for initial TOFU pairing (`Noise_XX`).
pub const HANDSHAKE_MODE_XX_PAIRING: u8 = 1;

/// Handshake preamble mode byte for fast pinned reconnects (`Noise_IK`).
pub const HANDSHAKE_MODE_IK_PINNED: u8 = 2;

/// Handshake preamble mode byte for encrypted video streaming sockets on `listen_port`.
pub const HANDSHAKE_MODE_VIDEO_STREAM: u8 = 3;

/// Noise handshake pattern for initial 6-digit TOFU pairing (`X25519 + ChaChaPoly + BLAKE2s`).
pub const NOISE_PATTERN_PAIRING: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";

/// Noise handshake pattern for fast reconnects to already-pinned peers.
pub const NOISE_PATTERN_SESSION: &str = "Noise_IK_25519_ChaChaPoly_BLAKE2s";

/// Errors during wire framing or datagram decoding.
#[derive(Debug, Error, Eq, PartialEq)]
pub enum ProtoError {
    #[error("invalid fast datagram length: expected {expected} bytes, got {actual}")]
    InvalidDatagramLength { expected: usize, actual: usize },
    #[error("protocol serialization error: {0}")]
    Serialization(String),
}

/// Unreliable, ultra-low-latency UDP datagram carrying coalesced mouse movement.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct FastDatagram {
    pub seq: u64,
    pub dx: i32,
    pub dy: i32,
}

impl FastDatagram {
    pub const WIRE_LEN: usize = 16;

    /// Encodes into a fixed 16-byte big-endian frame with zero heap allocation.
    #[inline]
    pub fn encode(self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..8].copy_from_slice(&self.seq.to_be_bytes());
        out[8..12].copy_from_slice(&self.dx.to_be_bytes());
        out[12..16].copy_from_slice(&self.dy.to_be_bytes());
        out
    }

    /// Decodes a 16-byte big-endian fast datagram frame.
    #[inline]
    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        if buf.len() != Self::WIRE_LEN {
            return Err(ProtoError::InvalidDatagramLength {
                expected: Self::WIRE_LEN,
                actual: buf.len(),
            });
        }
        let seq = u64::from_be_bytes(buf[0..8].try_into().expect("slice length checked"));
        let dx = i32::from_be_bytes(buf[8..12].try_into().expect("slice length checked"));
        let dy = i32::from_be_bytes(buf[12..16].try_into().expect("slice length checked"));
        Ok(Self { seq, dx, dy })
    }
}

/// Monotonic sequence filter dropping stale, duplicated, or out-of-order UDP datagrams.
#[derive(Copy, Clone, Debug, Default)]
pub struct ReplayGuard {
    last_seq: Option<u64>,
}

impl ReplayGuard {
    pub const fn new() -> Self {
        Self { last_seq: None }
    }

    /// Checks whether `seq` is strictly newer without advancing the watermark.
    ///
    /// Use this before AEAD verification so spoofed packets cannot advance `last_seq`.
    #[inline]
    pub fn would_accept(&self, seq: u64) -> bool {
        match self.last_seq {
            None => true,
            Some(prev) => seq > prev,
        }
    }

    /// Advances the monotonic watermark after AEAD authentication succeeds.
    #[inline]
    pub fn commit(&mut self, seq: u64) {
        if self.would_accept(seq) {
            self.last_seq = Some(seq);
        }
    }

    /// Returns `true` if `seq` is strictly newer than any previously accepted sequence number.
    #[inline]
    pub fn accept(&mut self, seq: u64) -> bool {
        if self.would_accept(seq) {
            self.commit(seq);
            true
        } else {
            false
        }
    }
}

/// Scheduling priority class on the reliable TCP control channel to prevent HoL blocking.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum ControlPriority {
    /// Immediate focus switching, discrete keys/clicks, edge enters, and heartbeats.
    Critical = 0,
    /// Window list snapshots, deltas, and icon cache miss requests.
    Normal = 1,
    /// Chunked icon bitmaps and clipboard payloads; always yields to Critical messages.
    Bulk = 2,
}

/// Outcome of a remote window focus escalation request.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum FocusOutcome {
    Focused,
    ElevatedDenied,
    CrossSpacePending,
    NotFound,
}

/// Reliable control-plane messages exchanged over encrypted `TCP_NODELAY`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ControlMessage {
    WindowListSnapshot {
        peer_id: PeerId,
        windows: Vec<WindowInfo>,
    },
    WindowDelta {
        peer_id: PeerId,
        updated: Vec<WindowInfo>,
        removed: Vec<WindowId>,
    },
    IconRequest {
        hash: [u8; 32],
    },
    IconChunk {
        hash: [u8; 32],
        offset: u32,
        total_len: u32,
        data: Vec<u8>,
    },
    FocusWindowReq {
        window_id: WindowId,
        warp_cursor: bool,
    },
    FocusWindowResp {
        window_id: WindowId,
        outcome: FocusOutcome,
    },
    KeyEvent {
        scan_code: u32,
        virtual_key: u32,
        pressed: bool,
    },
    MouseButton {
        button: u8,
        pressed: bool,
    },
    MouseWheel {
        delta_x: i32,
        delta_y: i32,
    },
    ScreenEdgeEnter {
        x: i32,
        y: i32,
    },
    ScreenEdgeLeave,
    ScreenEdgeReturn {
        edge: ScreenEdge,
        x: i32,
        y: i32,
    },
    MonitorTopologySync {
        peer_id: PeerId,
        monitors: Vec<MonitorRect>,
    },
    MonitorLinkSync {
        link: MonitorLink,
    },
    ClipboardOffer {
        offer_id: u64,
        mime: String,
        total_len: u32,
    },
    ClipboardChunk {
        offer_id: u64,
        offset: u32,
        data: Vec<u8>,
    },
    DirectLinkCapabilitySync {
        supported: bool,
        adapter_name: String,
        device_name: String,
        reason: String,
    },
    DirectLinkOffer {
        host_device_name: String,
        pin: String,
        tcp_port: u16,
        udp_port: u16,
    },
    DirectLinkAnswer {
        accepted: bool,
        local_p2p_ip: Option<String>,
        remote_p2p_ip: Option<String>,
        error: Option<String>,
    },
    DirectLinkTeardown,
    WindowStreamOffer {
        stream_id: u64,
        window_id: WindowId,
        target: StreamTarget,
        spawn_mode: StreamSpawnMode,
        title: String,
        app_name: String,
        width: u32,
        height: u32,
        fps: u8,
        bitrate_kbps: u32,
        stream_key: [u8; 32],
        /// When offered by the KVM listener, specifies its TCP `listen_port` for the video socket.
        /// When offered by the KVM initiator (`None`), the listener replies with `Some(listen_port)`.
        connect_port: Option<u16>,
    },
    WindowStreamAnswer {
        stream_id: u64,
        accepted: bool,
        reason: Option<String>,
        connect_port: Option<u16>,
    },
    WindowStreamStop {
        stream_id: u64,
        reason: Option<String>,
    },
    WindowStreamKeyframeReq {
        stream_id: u64,
    },
    WindowStreamInput {
        stream_id: u64,
        event: StreamInputEvent,
    },
    Heartbeat {
        timestamp_ms: u64,
    },
    Ping {
        seq: u64,
        sent_us: u64,
    },
    Pong {
        seq: u64,
        echo_us: u64,
    },
    /// The cursor over a streamed window changed. Sent by the PC that runs the app.
    WindowStreamCursor {
        stream_id: u64,
        cursor: StreamCursor,
    },
    /// The user disconnected on the sending PC, so the receiver should not try to reconnect.
    SessionEnd,
    /// Sent by the PC that shows a stream: the quality it wants. The sending PC applies it at once.
    WindowStreamQuality {
        stream_id: u64,
        /// 0 keeps the window at its own size.
        max_height: u32,
        fps: u8,
        bitrate_kbps: u32,
    },
    /// Sent by the PC that runs a streamed app when someone clicks the app there, for example on
    /// its taskbar button. The PC that shows the app treats it like a click on the taskbar button
    /// of its window: it comes to the front, or is minimized when it already is in front.
    WindowStreamToggle {
        stream_id: u64,
    },
    /// Sent by the PC where copied files are pasted: asks for `len` bytes at `offset` of file
    /// `index` in the file list offered as `transfer_id`.
    FileRead {
        req_id: u64,
        transfer_id: u64,
        index: u32,
        offset: u64,
        len: u32,
    },
    /// Answer to `FileRead`. Shorter than asked only at the end of the file.
    FileData {
        req_id: u64,
        data: Vec<u8>,
    },
    /// Answer to `FileRead` when the file can't be read.
    FileError {
        req_id: u64,
        message: String,
    },
    /// Asks the other PC to stream one of its windows here. It answers with a
    /// `WindowStreamOffer` for that window or with `WindowStreamDeclined`.
    WindowStreamRequest {
        window_id: WindowId,
    },
    WindowStreamDeclined {
        window_id: WindowId,
        reason: String,
    },
    /// The mouse and keyboard come to the receiver because of a hotkey. Its cursor goes back to
    /// where it was used last.
    SwitchEnter,
    /// Asks the other PC to start or stop sending what it plays.
    SoundRequest {
        on: bool,
    },
    /// 16-bit little-endian stereo samples at 48 kHz.
    SoundData {
        pcm: Vec<u8>,
    },
    /// Answer to `SoundRequest` when the sound can't be sent.
    SoundError {
        message: String,
    },
    /// The sender's microphone, in the same format as `SoundData`.
    MicData {
        pcm: Vec<u8>,
    },
    MicStop,
    /// Answer to `MicData` when the receiver can't pass it on to its programs.
    MicError {
        message: String,
    },
    /// Gamepad `index` of the sender changed, or was unplugged when there is no state.
    GamepadState {
        index: u8,
        state: Option<PadState>,
    },
    /// Answer to `GamepadState` when the receiver can't show it to games.
    GamepadError {
        message: String,
    },
    /// Which devices of the receiver the sender can show to its programs. Sent at the start and
    /// whenever it changes.
    DriverStatus {
        drivers: DeviceDrivers,
    },
    /// The sender shows its lock screen or an administrator prompt, where the mouse and keyboard
    /// of another PC do nothing. Sent whenever it changes.
    InputBlocked {
        blocked: bool,
    },
    /// Someone uses the sender and wants the receiver to stay awake too. Sent about twice a
    /// minute.
    StayAwake,
    /// How the receiver can wake the sender later. Sent once per session.
    WakeAdapters {
        adapters: Vec<WakeAdapter>,
    },
    /// Which video the sender can show besides H.264. Sent at the start and whenever it changes.
    VideoCodecs {
        hevc: bool,
    },
    /// Setting up a direct Wi-Fi link: the PC where it was turned on tells the other one what to do.
    DirectLinkStep {
        id: u64,
        step: LinkStep,
    },
    /// Answer to the `DirectLinkStep` with the same `id`.
    DirectLinkResult {
        id: u64,
        answer: LinkAnswer,
    },
}

/// What one PC does for a direct Wi-Fi link.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum LinkStep {
    /// Tell about the Wi-Fi here. Always the first step.
    Look,
    /// Open a Wi-Fi network of its own, next to the one it is on.
    OpenNetwork { name: String, password: String },
    /// Join that network. Refused by a PC whose Wi-Fi is in use.
    JoinNetwork { name: String, password: String },
    /// Be found by a Wi-Fi Direct search.
    BeFound { pin: String },
    /// Search for the PC with this name and pair with it over Wi-Fi Direct.
    Find { device_name: String, pin: String },
    /// Try whether the other PC can be reached over the new link.
    Reach { from: Ipv4Addr, to: SocketAddrV4 },
    /// It works: leave the network and go on over the link.
    Switch {
        own: Ipv4Addr,
        peer: SocketAddrV4,
        /// Whether this PC connects, because the firewall of the other one may not let it in.
        dial: bool,
    },
    /// Close what the steps before opened. `finished` when nothing more will be tried.
    Stop { finished: bool },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum LinkAnswer {
    Done,
    Wifi {
        /// Not connected to a network, so it can join another one.
        free: bool,
        /// The name a Wi-Fi Direct search shows.
        device_name: String,
        /// Where this PC listens.
        port: u16,
    },
    Linked {
        own: Ipv4Addr,
        peer: Ipv4Addr,
    },
    Failed(String),
    /// The user there turned it off.
    Cancelled,
}

impl ControlMessage {
    /// Assigns control-channel priority so bulk icons/clipboard never stall focus or input.
    pub const fn priority(&self) -> ControlPriority {
        match self {
            Self::FocusWindowReq { .. }
            | Self::FocusWindowResp { .. }
            | Self::WindowStreamToggle { .. }
            | Self::WindowStreamRequest { .. }
            | Self::WindowStreamDeclined { .. }
            | Self::KeyEvent { .. }
            | Self::MouseButton { .. }
            | Self::MouseWheel { .. }
            | Self::ScreenEdgeEnter { .. }
            | Self::GamepadState { .. }
            | Self::SwitchEnter
            | Self::InputBlocked { .. }
            | Self::ScreenEdgeLeave
            | Self::ScreenEdgeReturn { .. }
            | Self::DirectLinkOffer { .. }
            | Self::DirectLinkAnswer { .. }
            | Self::DirectLinkTeardown
            | Self::DirectLinkStep { .. }
            | Self::DirectLinkResult { .. }
            | Self::WindowStreamStop { .. }
            | Self::WindowStreamKeyframeReq { .. }
            | Self::WindowStreamInput { .. }
            | Self::WindowStreamCursor { .. }
            | Self::SessionEnd
            | Self::Heartbeat { .. }
            | Self::Ping { .. }
            | Self::Pong { .. } => ControlPriority::Critical,
            Self::WindowListSnapshot { .. }
            | Self::WindowDelta { .. }
            | Self::IconRequest { .. }
            | Self::MonitorTopologySync { .. }
            | Self::MonitorLinkSync { .. }
            | Self::DirectLinkCapabilitySync { .. }
            | Self::WindowStreamOffer { .. }
            | Self::WindowStreamQuality { .. }
            | Self::WindowStreamAnswer { .. }
            | Self::FileRead { .. }
            | Self::SoundRequest { .. }
            | Self::SoundData { .. }
            | Self::SoundError { .. }
            | Self::MicData { .. }
            | Self::MicStop
            | Self::MicError { .. }
            | Self::GamepadError { .. }
            | Self::DriverStatus { .. }
            | Self::FileError { .. }
            | Self::StayAwake
            | Self::WakeAdapters { .. }
            | Self::VideoCodecs { .. } => ControlPriority::Normal,
            Self::IconChunk { .. }
            | Self::ClipboardOffer { .. }
            | Self::ClipboardChunk { .. }
            | Self::FileData { .. } => ControlPriority::Bulk,
        }
    }
}
