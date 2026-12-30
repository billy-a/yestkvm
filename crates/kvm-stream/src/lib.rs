//! Hardware-accelerated per-window video streaming (`WGC + Media Foundation H.264 + DXGI`),
//! encrypted dedicated TCP media transport (`ChaCha20-Poly1305`), and viewer input capture.

#[cfg(target_os = "windows")]
mod monitor_scale;
mod rate;
pub mod refine;
pub mod session;
#[cfg(all(test, target_os = "windows"))]
mod slow_network_tests;
pub mod transport;

#[cfg(target_os = "windows")]
pub mod vdd_display;
#[cfg(target_os = "windows")]
pub mod vdd_driver;
#[cfg(target_os = "windows")]
mod win_capture;
#[cfg(target_os = "windows")]
mod win_codec;
#[cfg(target_os = "windows")]
mod win_viewer;

pub use kvm_core::{
    DisplayOutputInfo, PeerId, ScreenEdge, StreamInputEvent, StreamSpawnMode, StreamTarget,
    VddState, WindowId,
};
pub use session::{
    SelfTestReport, ViewerRequest, WindowStreamReceiverHandle, WindowStreamSenderHandle,
    run_display_loopback_self_test, run_local_loopback_self_test,
};
pub use transport::{
    HANDSHAKE_MODE_VIDEO_STREAM, LatestFrameSlot, VIDEO_PREAMBLE_LEN, VIDEO_PROTOCOL_VERSION,
    VideoFrameCipher, decode_video_preamble, encode_video_preamble, read_encrypted_video_frame,
    tune_video_tcp_stream, write_encrypted_video_frame,
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Flag bit indicating `EncodedVideoFrame::payload` starts with an IDR keyframe + SPS/PPS.
pub const FRAME_FLAG_KEYFRAME: u8 = 1 << 0;

/// Streaming resolution, frame-rate, and H.264 target bitrate preset.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum StreamQualityPreset {
    Lite,
    #[default]
    Balanced,
    GameLowLatency,
    /// Chosen by hand. `max_height` 0 keeps the window at its own size.
    Custom {
        max_height: u32,
        fps: u8,
        bitrate_kbps: u32,
    },
}

/// Largest size sent at "native", the most hardware H.264 encoders accept.
const NATIVE_MAX: (u32, u32) = (4096, 2304);

impl StreamQualityPreset {
    pub const FPS_RANGE: (u8, u8) = (15, 120);
    pub const MBPS_RANGE: (u32, u32) = (1, 100);

    /// Reads a preset name, or a custom setting such as `custom 1440p 60fps 30mbps`. Missing or
    /// out of range parts fall back to 1080p, 60 fps and 20 Mbps, or to the nearest allowed value.
    pub fn from_str_lossy(raw: &str) -> Self {
        let raw = raw.trim().to_ascii_lowercase();
        let mut words = raw.split_whitespace();
        match words.next().unwrap_or_default() {
            "lite" | "low" => Self::Lite,
            "game" | "game_low_latency" | "gamelowlatency" | "high" | "ultra" => {
                Self::GameLowLatency
            }
            "custom" => {
                let (mut max_height, mut fps, mut mbps) = (1080u32, 60u32, 20u32);
                for word in words {
                    if word == "native" {
                        max_height = 0;
                    } else if let Some(n) = word.strip_suffix("fps") {
                        fps = n.parse().unwrap_or(fps);
                    } else if let Some(n) = word.strip_suffix("mbps") {
                        mbps = n.parse().unwrap_or(mbps);
                    } else if let Some(n) = word.strip_suffix('p') {
                        max_height = n.parse().unwrap_or(max_height);
                    }
                }
                Self::custom(max_height, fps, mbps.saturating_mul(1000))
            }
            _ => Self::Balanced,
        }
    }

    /// A custom setting with every value kept in range.
    pub fn custom(max_height: u32, fps: u32, bitrate_kbps: u32) -> Self {
        let max_height = if max_height == 0 || max_height >= NATIVE_MAX.1 {
            0
        } else {
            max_height.max(360)
        };
        let fps = fps.clamp(u32::from(Self::FPS_RANGE.0), u32::from(Self::FPS_RANGE.1)) as u8;
        let mbps = bitrate_kbps
            .div_ceil(1000)
            .clamp(Self::MBPS_RANGE.0, Self::MBPS_RANGE.1);
        Self::Custom {
            max_height,
            fps,
            bitrate_kbps: mbps * 1000,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Lite => "Lite 30fps",
            Self::Balanced => "Balanced 60fps",
            Self::GameLowLatency => "Game 60fps",
            Self::Custom { .. } => "Custom",
        }
    }

    pub const fn max_fps(self) -> u8 {
        match self {
            Self::Lite => 30,
            Self::Balanced | Self::GameLowLatency => 60,
            Self::Custom { fps, .. } => fps,
        }
    }

    pub const fn bitrate_kbps(self) -> u32 {
        match self {
            Self::Lite => 6_000,
            Self::Balanced => 12_000,
            Self::GameLowLatency => 20_000,
            Self::Custom { bitrate_kbps, .. } => bitrate_kbps,
        }
    }

    pub const fn max_dimensions(self) -> (u32, u32) {
        match self {
            Self::Lite => (1280, 720),
            // Still text is only exact at the window's own size.
            Self::Balanced => NATIVE_MAX,
            Self::GameLowLatency => (2560, 1440),
            Self::Custom { max_height: 0, .. } => NATIVE_MAX,
            Self::Custom { max_height, .. } => (max_height * 16 / 9, max_height),
        }
    }
}

impl StreamQualityPreset {
    /// Height the picture is made smaller to, 0 when it keeps the size of the window.
    pub const fn max_height(self) -> u32 {
        match self.max_dimensions() {
            NATIVE_MAX => 0,
            (_, height) => height,
        }
    }
}

impl std::fmt::Display for StreamQualityPreset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::Lite => f.write_str("lite"),
            Self::Balanced => f.write_str("balanced"),
            Self::GameLowLatency => f.write_str("game"),
            Self::Custom {
                max_height,
                fps,
                bitrate_kbps,
            } => {
                f.write_str("custom ")?;
                if max_height == 0 {
                    f.write_str("native")?;
                } else {
                    write!(f, "{max_height}p")?;
                }
                write!(f, " {fps}fps {}mbps", bitrate_kbps / 1000)
            }
        }
    }
}

/// Encoded bitstream format carried inside [`EncodedVideoFrame`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum StreamCodec {
    H264AnnexB,
    RawRgbaTest,
    /// Exact pixels of tiles that stopped changing, see [`refine`].
    LosslessTiles,
    HevcAnnexB,
}

impl StreamCodec {
    pub const fn as_tag(self) -> u8 {
        match self {
            Self::H264AnnexB => 1,
            Self::RawRgbaTest => 2,
            Self::LosslessTiles => 3,
            Self::HevcAnnexB => 4,
        }
    }

    pub const fn short_name(self) -> &'static str {
        match self {
            Self::H264AnnexB => "H.264",
            Self::RawRgbaTest => "RGBA",
            Self::LosslessTiles => "PNG",
            Self::HevcAnnexB => "HEVC",
        }
    }

    pub const fn video(self) -> Option<VideoCodec> {
        match self {
            Self::H264AnnexB => Some(VideoCodec::H264),
            Self::HevcAnnexB => Some(VideoCodec::Hevc),
            Self::RawRgbaTest | Self::LosslessTiles => None,
        }
    }
}

/// Encrypted media packet header + payload exchanged over the dedicated video TCP channel.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct EncodedVideoFrame {
    pub seq: u64,
    pub pts_us: u64,
    pub width: u32,
    pub height: u32,
    pub flags: u8,
    pub codec: StreamCodec,
    pub payload: Vec<u8>,
    /// Tiles this frame changes, so the viewer stops showing their exact pixels.
    pub changed: Vec<refine::TileStamp>,
}

/// Local OS encoder/capture readiness surfaced in Settings & CLI diagnostics.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StreamCapabilities {
    pub supported: bool,
    pub hw_encoder: bool,
    pub encoder_name: String,
    pub summary: String,
}

/// Live telemetry snapshot for an active inbound or outbound streamed window.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ActiveStreamStats {
    pub stream_id: u64,
    pub window_id: WindowId,
    pub title: String,
    pub app_name: String,
    pub outbound: bool,
    pub width: u32,
    pub height: u32,
    pub fps: u16,
    pub bitrate_kbps: u32,
    pub frames_processed: u64,
    pub frames_dropped: u64,
    pub codec_name: String,
    pub game_mouse_locked: bool,
    pub is_display: bool,
}

/// Enumerates attached local displays (physical + virtual `IddCx` VDD outputs) on Windows.
pub fn probe_display_outputs() -> Vec<DisplayOutputInfo> {
    #[cfg(target_os = "windows")]
    {
        win_capture::probe_display_outputs()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Vec::new()
    }
}

/// Current virtual monitor state from the live display paths and Plug and Play.
pub fn vdd_state() -> VddState {
    #[cfg(target_os = "windows")]
    {
        vdd_display::vdd_state_from(&vdd_display::active_paths(), vdd_driver::driver_presence())
    }
    #[cfg(not(target_os = "windows"))]
    {
        VddState::NotInstalled
    }
}

/// Downloads and installs the signed Virtual Display Driver (one UAC prompt).
pub fn install_vdd_driver() -> Result<String, String> {
    #[cfg(target_os = "windows")]
    {
        vdd_driver::install_driver()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err("Virtual Display Driver installation is Windows-only.".into())
    }
}

/// Elevated half of [`install_vdd_driver`]; only meaningful from an administrator process.
pub fn install_vdd_driver_elevated(inf: &std::path::Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        vdd_driver::install_driver_elevated(inf)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = inf;
        Err("Virtual Display Driver installation is Windows-only.".into())
    }
}

/// Removes the Virtual Display Driver (one UAC prompt). Turn the virtual monitor off first.
pub fn uninstall_vdd_driver() -> Result<String, String> {
    #[cfg(target_os = "windows")]
    {
        vdd_driver::uninstall_driver()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err("The Virtual Display Driver is Windows-only.".into())
    }
}

/// Elevated half of [`uninstall_vdd_driver`]. Returns the exit code of the process.
pub fn uninstall_vdd_driver_elevated() -> i32 {
    #[cfg(target_os = "windows")]
    {
        vdd_driver::uninstall_driver_elevated()
    }
    #[cfg(not(target_os = "windows"))]
    {
        2
    }
}

/// The screen that will show what is on the virtual monitor.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ViewingScreen {
    pub width: u32,
    pub height: u32,
    /// Display scale in percent.
    pub scale: u32,
}

/// Extends the desktop onto the virtual monitor and returns its GDI name. The monitor becomes at
/// least as large as `screen` if the driver can, with the same scale.
pub fn extend_virtual_display(screen: Option<ViewingScreen>) -> Result<String, String> {
    #[cfg(target_os = "windows")]
    {
        vdd_display::extend_virtual_display(screen)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = screen;
        Err("Virtual displays are Windows-only.".into())
    }
}

/// Changes how large everything on the virtual monitor is, in percent. Returns the scale it got.
pub fn scale_virtual_display(percent: u32) -> Result<u32, String> {
    #[cfg(target_os = "windows")]
    {
        vdd_display::scale_virtual_display(percent)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = percent;
        Err("Virtual displays are Windows-only.".into())
    }
}

/// Moves windows off the virtual monitor and detaches it. Returns `(moved, stuck)`.
pub fn detach_virtual_display() -> Result<(usize, usize), String> {
    #[cfg(target_os = "windows")]
    {
        vdd_display::detach_virtual_display()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok((0, 0))
    }
}

#[cfg(target_os = "windows")]
pub use vdd_display::{
    ResizedWindow, SavedPlacement, ScreenRect, cursor_on_taskbar, is_maximized, is_minimized,
    minimize_window, park_window, resize_sent_window, undo_resize, unminimize_window,
    unpark_window, window_in_rects, window_scale,
};

#[cfg(not(target_os = "windows"))]
mod no_parking {
    pub type ScreenRect = (i32, i32, i32, i32);
    #[derive(Clone, Copy)]
    pub struct SavedPlacement(());
    pub fn window_in_rects(_window: u64, _rects: &[ScreenRect]) -> Option<bool> {
        None
    }
    pub fn window_scale(_window: u64) -> Option<u32> {
        None
    }
    pub fn park_window(_window: u64, _rect: ScreenRect) -> Result<SavedPlacement, String> {
        Err("Virtual displays are Windows-only.".into())
    }
    pub fn unpark_window(_window: u64, _saved: Option<SavedPlacement>) -> Result<(), String> {
        Ok(())
    }
    #[derive(Clone, Copy)]
    pub struct ResizedWindow(());
    pub fn resize_sent_window(
        _window: u64,
        _size: (i32, i32),
        _rects: &[ScreenRect],
        resized: Option<ResizedWindow>,
    ) -> Option<ResizedWindow> {
        resized
    }
    pub fn undo_resize(_window: u64, _resized: ResizedWindow) {}
    pub fn unminimize_window(_window: u64) -> bool {
        false
    }
    pub fn is_minimized(_window: u64) -> bool {
        false
    }
    pub fn minimize_window(_window: u64) {}
    pub fn cursor_on_taskbar() -> bool {
        false
    }
    pub fn is_maximized(_window: u64) -> bool {
        false
    }
}
#[cfg(not(target_os = "windows"))]
pub use no_parking::{
    ResizedWindow, SavedPlacement, ScreenRect, cursor_on_taskbar, is_maximized, is_minimized,
    minimize_window, park_window, resize_sent_window, undo_resize, unminimize_window,
    unpark_window, window_in_rects, window_scale,
};

/// Signals whenever Windows reports a display layout change. Never fires elsewhere.
pub fn watch_display_changes() -> flume::Receiver<()> {
    #[cfg(target_os = "windows")]
    {
        vdd_display::watch_display_changes()
    }
    #[cfg(not(target_os = "windows"))]
    {
        let (tx, rx) = flume::bounded(1);
        std::mem::forget(tx);
        rx
    }
}

/// Probes available Windows Media Foundation / WGC streaming capabilities on this PC.
pub fn probe_local_stream_capabilities() -> StreamCapabilities {
    #[cfg(target_os = "windows")]
    {
        win_codec::probe_local_stream_capabilities()
    }
    #[cfg(not(target_os = "windows"))]
    {
        StreamCapabilities {
            supported: false,
            hw_encoder: false,
            encoder_name: "Unsupported on this OS".into(),
            summary: "Per-window WGC + Media Foundation streaming is Windows-only for now".into(),
        }
    }
}

/// Whether this PC shows HEVC video. Takes a moment the first time.
pub fn decodes_hevc() -> bool {
    #[cfg(target_os = "windows")]
    {
        win_codec::decodes_hevc()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Scales and aligns `(src_w, src_h)` to even H.264 macroblock-friendly dimensions clamped to `>= 64`.
pub fn align_and_clamp_dimensions(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let sw = src_w.max(64);
    let sh = src_h.max(64);
    let mw = max_w.max(64);
    let mh = max_h.max(64);

    let (scaled_w, scaled_h) = if sw <= mw && sh <= mh {
        (sw, sh)
    } else {
        let sx = f64::from(mw) / f64::from(sw);
        let sy = f64::from(mh) / f64::from(sh);
        let scale = sx.min(sy);
        (
            ((f64::from(sw) * scale).round() as u32).max(64),
            ((f64::from(sh) * scale).round() as u32).max(64),
        )
    };

    let even_w = (scaled_w & !1).max(64);
    let even_h = (scaled_h & !1).max(64);
    (even_w, even_h)
}

/// The part of a `src` sized capture that becomes a `dst` sized video frame. When `dst` only
/// dropped the odd last row or column, that pixel is cut off rather than every pixel resampled,
/// which would blur text.
pub fn encode_source_size(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> (u32, u32) {
    let trims = |src: u32, dst: u32| src >= dst && src - dst <= 1;
    if trims(src_w, dst_w) && trims(src_h, dst_h) {
        (dst_w, dst_h)
    } else {
        (src_w, src_h)
    }
}

/// Computes centered aspect-preserving `(x, y, w, h)` letterbox rectangle inside `(client_w, client_h)`.
/// Video at most a few pixels smaller than the window is drawn pixel for pixel, since scaling it by
/// such a tiny amount blurs everything.
pub fn compute_letterbox_viewport(
    client_w: i32,
    client_h: i32,
    video_w: u32,
    video_h: u32,
) -> (i32, i32, i32, i32) {
    const SLACK: i32 = 4;
    let cw = client_w.max(1);
    let ch = client_h.max(1);
    let (vw_px, vh_px) = (video_w.max(1) as i32, video_h.max(1) as i32);
    if (0..=SLACK).contains(&(cw - vw_px)) && (0..=SLACK).contains(&(ch - vh_px)) {
        return ((cw - vw_px) / 2, (ch - vh_px) / 2, vw_px, vh_px);
    }
    let vw = video_w.max(1) as f64;
    let vh = video_h.max(1) as f64;
    let scale = (f64::from(cw) / vw).min(f64::from(ch) / vh);
    let draw_w = ((vw * scale).round() as i32).clamp(1, cw);
    let draw_h = ((vh * scale).round() as i32).clamp(1, ch);
    let x = (cw - draw_w) / 2;
    let y = (ch - draw_h) / 2;
    (x, y, draw_w, draw_h)
}

/// Square icon for a viewer window, as top-down 32bpp BGRA.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ViewerIcon {
    pub side: u16,
    pub bgra: Vec<u8>,
}

/// Maps client cursor coordinates `(px, py)` inside a letterboxed `viewport` into normalized `0..=65535` space.
pub fn map_client_point_to_norm(
    px: i32,
    py: i32,
    viewport: (i32, i32, i32, i32),
) -> Option<(u16, u16)> {
    let (vx, vy, vw, vh) = viewport;
    if vw <= 1 || vh <= 1 {
        return None;
    }
    if px < vx || py < vy || px >= vx + vw || py >= vy + vh {
        return None;
    }
    let rx = px - vx;
    let ry = py - vy;
    let u = ((f64::from(rx) / f64::from(vw - 1)) * 65535.0)
        .round()
        .clamp(0.0, 65535.0) as u16;
    let v = ((f64::from(ry) / f64::from(vh - 1)) * 65535.0)
        .round()
        .clamp(0.0, 65535.0) as u16;
    Some((u, v))
}

/// Clamps a client point into `viewport` so a captured drag keeps tracking past its edges.
pub fn clamp_to_viewport(px: i32, py: i32, viewport: (i32, i32, i32, i32)) -> (i32, i32) {
    let (vx, vy, vw, vh) = viewport;
    (
        px.clamp(vx, vx + vw.max(1) - 1),
        py.clamp(vy, vy + vh.max(1) - 1),
    )
}

/// Generates 32 cryptographically random bytes for a per-window video stream session key.
pub fn generate_stream_key() -> Result<[u8; 32], String> {
    let mut key = [0u8; 32];
    getrandom::fill(&mut key).map_err(|e| format!("CSPRNG failure generating stream key: {e}"))?;
    Ok(key)
}

/// Derives the 32-byte video-stream authentication token bound to `(stream_key, stream_id)`.
pub fn derive_stream_auth_token(stream_key: &[u8; 32], stream_id: u64) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(stream_key);
    hasher.update(stream_id.to_be_bytes());
    hasher.update(b"yestkvm-stream-auth");
    hasher.finalize().into()
}

/// How the video of a stream is compressed.
#[derive(Copy, Clone, Debug, Default, Eq, Hash, PartialEq)]
pub enum VideoCodec {
    #[default]
    H264,
    Hevc,
}

impl VideoCodec {
    pub const fn name(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
        }
    }

    pub const fn stream_codec(self) -> StreamCodec {
        match self {
            Self::H264 => StreamCodec::H264AnnexB,
            Self::Hevc => StreamCodec::HevcAnnexB,
        }
    }

    const fn unit_type(self, first_byte: u8) -> u8 {
        match self {
            Self::H264 => first_byte & 0x1F,
            Self::Hevc => first_byte >> 1 & 0x3F,
        }
    }

    /// Looks through a packet of an encoder, in Annex-B form, and takes out what only fills it up.
    pub fn read_packet(self, data: &[u8]) -> VideoPacket {
        // SPS and PPS, for HEVC after a VPS.
        let (needed, filler, keyframes): (&[u8], u8, _) = match self {
            Self::H264 => (&[7, 8], 12, 5..=5),
            Self::Hevc => (&[32, 33, 34], 38, 16..=21),
        };
        let mut packet = VideoPacket::default();
        let mut headers = Vec::new();
        let mut found = Vec::new();
        for unit in annexb_units(data) {
            let bytes = &data[unit.start..unit.end];
            let kind = self.unit_type(data[unit.body]);
            if kind == filler {
                continue;
            }
            packet.data.extend_from_slice(bytes);
            packet.keyframe |= keyframes.contains(&kind);
            if needed.contains(&kind) {
                headers.extend_from_slice(bytes);
                found.push(kind);
            }
        }
        let complete = needed.iter().all(|kind| found.contains(kind));
        packet.headers = complete.then_some(headers);
        packet
    }
}

/// See [`VideoCodec::read_packet`].
#[derive(Debug, Default)]
pub struct VideoPacket {
    pub data: Vec<u8>,
    /// The parameter sets, if all of them are there. A decoder can't start without.
    pub headers: Option<Vec<u8>>,
    /// It has a picture that needs no other one.
    pub keyframe: bool,
}

struct AnnexBUnit {
    /// Where its start code begins.
    start: usize,
    body: usize,
    end: usize,
}

fn annexb_units(data: &[u8]) -> Vec<AnnexBUnit> {
    let mut starts = Vec::new();
    let mut i = 0usize;
    while i + 3 <= data.len() {
        if i + 4 <= data.len() && data[i..i + 4] == [0, 0, 0, 1] {
            starts.push((i, 4));
            i += 4;
        } else if data[i..i + 3] == [0, 0, 1] {
            starts.push((i, 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    let ends = starts.iter().skip(1).map(|s| s.0).chain([data.len()]);
    let units = starts
        .iter()
        .zip(ends)
        .map(|(&(start, code), end)| AnnexBUnit {
            start,
            body: start + code,
            end,
        });
    units.filter(|u| u.body < u.end).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn custom_quality_reads_back_what_it_wrote() {
        let q = StreamQualityPreset::from_str_lossy("custom 1440p 120fps 30mbps");
        assert_eq!(q.to_string(), "custom 1440p 120fps 30mbps");
        assert_eq!(q.max_dimensions(), (2560, 1440));
        assert_eq!(q.max_fps(), 120);
        assert_eq!(q.bitrate_kbps(), 30_000);
        assert_eq!(StreamQualityPreset::from_str_lossy(&q.to_string()), q);

        let native = StreamQualityPreset::from_str_lossy("custom native 60fps 50mbps");
        assert_eq!(native.to_string(), "custom native 60fps 50mbps");
        assert_eq!(native.max_dimensions(), (4096, 2304));
    }

    #[test]
    fn presets_keep_their_names_and_custom_values_stay_in_range() {
        for p in ["lite", "balanced", "game"] {
            assert_eq!(StreamQualityPreset::from_str_lossy(p).to_string(), p);
        }
        let wild = StreamQualityPreset::from_str_lossy("custom 9999p 500fps 0mbps");
        assert_eq!(wild.max_fps(), 120);
        assert_eq!(wild.bitrate_kbps(), 1_000);
        assert_eq!(wild.max_dimensions(), (4096, 2304));
        let partial = StreamQualityPreset::from_str_lossy("custom");
        assert_eq!(partial.to_string(), "custom 1080p 60fps 20mbps");
    }

    use super::*;

    #[test]
    fn align_dimensions_preserves_aspect_and_evens() {
        assert_eq!(
            align_and_clamp_dimensions(2560, 1600, 1920, 1080),
            (1728, 1080)
        );
        assert_eq!(align_and_clamp_dimensions(801, 603, 1920, 1080), (800, 602));
        assert_eq!(align_and_clamp_dimensions(17, 19, 1280, 720), (64, 64));
    }

    #[test]
    fn rounding_to_even_crops_instead_of_scaling() {
        assert_eq!(encode_source_size(801, 603, 800, 602), (800, 602));
        assert_eq!(encode_source_size(800, 602, 800, 602), (800, 602));
        // A real downscale still uses the whole window.
        assert_eq!(encode_source_size(2560, 1600, 1728, 1080), (2560, 1600));
        // Tiny windows are scaled up to the minimum size.
        assert_eq!(encode_source_size(17, 19, 64, 64), (17, 19));
    }

    #[test]
    fn video_almost_the_size_of_the_window_is_drawn_pixel_for_pixel() {
        assert_eq!(
            compute_letterbox_viewport(1001, 701, 1000, 700),
            (0, 0, 1000, 700)
        );
        assert_eq!(
            compute_letterbox_viewport(1004, 703, 1000, 700),
            (2, 1, 1000, 700)
        );
        // Clearly bigger windows still scale the video up.
        assert_eq!(
            compute_letterbox_viewport(2000, 1400, 1000, 700),
            (0, 0, 2000, 1400)
        );
    }

    #[test]
    fn letterbox_and_mouse_mapping_preserve_bounds() {
        let vp = compute_letterbox_viewport(1600, 900, 1280, 960);
        assert_eq!(vp, (200, 0, 1200, 900));
        assert_eq!(map_client_point_to_norm(100, 450, vp), None);
        assert_eq!(map_client_point_to_norm(200, 0, vp), Some((0, 0)));
        assert_eq!(
            map_client_point_to_norm(1399, 899, vp),
            Some((65535, 65535))
        );
    }

    #[test]
    fn captured_drag_outside_viewport_clamps_to_edges() {
        let vp = (200, 0, 1200, 900);
        assert_eq!(clamp_to_viewport(10, -5, vp), (200, 0));
        assert_eq!(clamp_to_viewport(5000, 5000, vp), (1399, 899));
        assert_eq!(clamp_to_viewport(300, 40, vp), (300, 40));
    }

    #[test]
    fn headers_keyframes_and_filling_are_found_in_both_codecs() {
        let au = [
            0, 0, 0, 1, 0x67, 0x42, 0xE0, 0x1E, // SPS (7)
            0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80, // PPS (8)
            0, 0, 1, 0x65, 0x88, 0x84, 0x21, // IDR (5)
        ];
        let packet = VideoCodec::H264.read_packet(&au);
        assert!(packet.keyframe);
        assert_eq!(packet.headers.as_deref(), Some(&au[..16]));
        assert_eq!(packet.data, au);
        let mut filled = au.to_vec();
        filled.extend_from_slice(&[0, 0, 0, 1, 0x0C, 0xFF, 0xFF, 0x80]);
        assert_eq!(VideoCodec::H264.read_packet(&filled).data, au);

        let hevc = [
            0, 0, 0, 1, 0x40, 0x01, 0x0C, // VPS (32)
            0, 0, 0, 1, 0x42, 0x01, 0x01, // SPS (33)
            0, 0, 0, 1, 0x44, 0x01, 0xC1, // PPS (34)
            0, 0, 1, 0x26, 0x01, 0xAF, // IDR (19)
        ];
        let packet = VideoCodec::Hevc.read_packet(&hevc);
        assert!(packet.keyframe);
        assert_eq!(packet.headers.as_deref(), Some(&hevc[..21]));
        assert_eq!(packet.data, hevc);
        assert_eq!(VideoCodec::Hevc.read_packet(&hevc[7..]).headers, None);
        let filled = [0, 0, 1, 0x02, 0x01, 0xD0, 0, 0, 1, 0x4C, 0x01, 0xFF, 0x80];
        let packet = VideoCodec::Hevc.read_packet(&filled);
        assert_eq!(
            (packet.data.as_slice(), packet.keyframe),
            (&filled[..6], false)
        );
    }

    #[test]
    fn auth_token_is_bound_to_key_and_stream_id() {
        let key = [0x42u8; 32];
        let a = derive_stream_auth_token(&key, 100);
        let b = derive_stream_auth_token(&key, 101);
        assert_ne!(a, b);
    }
}
