use serde::{Deserialize, Serialize};
use std::fmt;

/// Unique 32-byte cryptographic identifier for a paired or local peer.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
pub struct PeerId(pub [u8; 32]);

impl PeerId {
    /// Creates a `PeerId` from a raw 32-byte array.
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Returns the underlying 32-byte fingerprint.
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Returns a compact 8-character lowercase hex prefix for UI badges and logs.
    pub fn short_hex(&self) -> String {
        format!(
            "{:02x}{:02x}{:02x}{:02x}",
            self.0[0], self.0[1], self.0[2], self.0[3]
        )
    }
}

impl fmt::Debug for PeerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PeerId({})", self.short_hex())
    }
}

impl fmt::Display for PeerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

/// Platform-agnostic handle identifier for a window (`HWND` on Windows, `CGWindowID` on macOS).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
pub struct WindowId(pub u64);

/// Metadata for a single active window participating in Unified Alt+Tab.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub peer_id: PeerId,
    pub peer_name: String,
    pub window_id: WindowId,
    pub app_name: String,
    pub title: String,
    /// SHA-256 digest of the normalized RGBA/PNG icon bitmap; pixels are fetched only on cache miss.
    pub icon_hash: Option<[u8; 32]>,
    /// SHA-256 digest of the scaled live window preview thumbnail; fetched on cache miss.
    #[serde(default)]
    pub thumbnail_hash: Option<[u8; 32]>,
    /// True when UIPI (Windows elevated Admin process) blocks standard-privilege focus control.
    pub is_elevated: bool,
    /// Monotonic or epoch millisecond timestamp of last activation for cross-PC MRU ordering.
    pub last_active_ms: u64,
}

/// Display DPI scaling percentage (100 = 96 DPI / 1.0x, 150 = 1.5x, 200 = 2.0x).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DpiScale(pub u32);

impl DpiScale {
    pub const STANDARD: Self = Self(100);

    /// Converts a raw Win32 DPI value (base 96) into the nearest rounded percentage, clamped >= 50%.
    pub fn from_dpi(dpi: u32) -> Self {
        let pct = ((dpi.saturating_mul(100)).saturating_add(48)) / 96;
        Self(pct.max(50))
    }

    /// Returns the scaling multiplier (e.g., `2.0` for 200%).
    pub fn factor(self) -> f64 {
        f64::from(self.0.max(50)) / 100.0
    }
}

impl Default for DpiScale {
    fn default() -> Self {
        Self::STANDARD
    }
}

/// Virtual desktop coordinates and DPI metadata for a physical monitor on a peer.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MonitorRect {
    pub id: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub dpi_scale: DpiScale,
}

/// Cardinal edge of a monitor used for screen-edge transitions.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum ScreenEdge {
    Left,
    Right,
    Top,
    Bottom,
}

impl ScreenEdge {
    /// Returns the reciprocal edge on the neighboring display (`Left <-> Right`, `Top <-> Bottom`).
    pub const fn opposite(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
            Self::Top => Self::Bottom,
            Self::Bottom => Self::Top,
        }
    }
}

/// High-level state of the local KVM coordinator.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum KvmState {
    Local,
    Remote(PeerId),
    OverlayActive,
    Pairing(PeerId),
}

/// Input event forwarded from a remote window-stream viewer back to the streamed host window.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum StreamInputEvent {
    /// Normalized `0..=65535` cursor position inside the streamed video viewport.
    MouseMoveAbs { u_norm: u16, v_norm: u16 },
    /// Relative mouse delta used when FPS Game Mouse Lock (`Ctrl+Alt+G`) is active.
    MouseDelta { dx: i32, dy: i32 },
    /// Mouse button press/release (`1=Left, 2=Right, 3=Middle, 4=X1, 5=X2`).
    MouseButton { button: u8, pressed: bool },
    /// Horizontal/vertical scroll wheel delta in Win32 wheel units (`120` per detent).
    MouseWheel { delta_x: i32, delta_y: i32 },
    /// Keyboard event forwarded with hardware scan code + Win32 virtual key.
    KeyEvent {
        scan_code: u32,
        virtual_key: u32,
        pressed: bool,
    },
    /// Explicit request to focus or restore the streamed host window.
    FocusRequest,
    /// Viewer lost focus or closed: release every key and button it pressed on the host.
    ReleaseAll,
    /// The viewer was resized: make the streamed window this many pixels, so it stays 1:1.
    Resize { width: u32, height: u32 },
    /// How large the app should look, as a Windows display scale in percent.
    Scale { percent: u32 },
}

impl StreamInputEvent {
    /// Moves, scrolls or presses with the mouse. Letting go of a button is not included, because
    /// that always has to arrive.
    pub const fn uses_mouse(&self) -> bool {
        matches!(
            self,
            Self::MouseMoveAbs { .. }
                | Self::MouseDelta { .. }
                | Self::MouseWheel { .. }
                | Self::MouseButton { pressed: true, .. }
        )
    }
}

/// Mouse cursor of a streamed app, so its viewer can show the same one.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum StreamCursor {
    /// A standard Windows cursor, by its `IDC_*` number. See [`SYSTEM_CURSORS`].
    System(u16),
    Hidden,
    /// A cursor the app draws itself.
    Image {
        width: u16,
        height: u16,
        hot_x: u16,
        hot_y: u16,
        bgra: Vec<u8>,
    },
}

/// `IDC_ARROW`.
pub const ARROW_CURSOR: u16 = 32512;

/// Arrow, text, wait, cross, up, four resize directions, move, no, hand, app starting, help, pin
/// and person.
pub const SYSTEM_CURSORS: [u16; 16] = [
    ARROW_CURSOR,
    32513,
    32514,
    32515,
    32516,
    32642,
    32643,
    32644,
    32645,
    32646,
    32648,
    32649,
    32650,
    32651,
    32671,
    32672,
];

/// Larger cursor images are not sent or accepted.
pub const MAX_CURSOR_SIZE: u16 = 128;

/// Identifies whether a stream captures a single window or an entire local/virtual monitor.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum StreamTarget {
    Window(WindowId),
    Display {
        monitor_id: String,
        rect_x: i32,
        rect_y: i32,
        rect_w: i32,
        rect_h: i32,
    },
}

/// Initial presentation/positioning behavior requested when the remote DXGI viewer opens.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum StreamSpawnMode {
    #[default]
    NormalWindow,
    DragAtCursor {
        cursor_x: i32,
        cursor_y: i32,
    },
    BorderlessFullscreen,
}

/// Metadata for a local physical or virtual (`IddCx` VDD) display output.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DisplayOutputInfo {
    pub monitor_id: String,
    pub adapter_name: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub dpi_scale: u32,
    pub is_primary: bool,
    pub is_virtual: bool,
    /// Monitor name from Windows (for example `VDD by MTT`).
    #[serde(default)]
    pub friendly_name: String,
    /// Stable monitor device path; unlike `monitor_id` it survives Extend and Detach.
    #[serde(default)]
    pub device_path: String,
    #[serde(default)]
    pub refresh_hz: u32,
}

/// Where the virtual monitor stands, from driver install to a separate extended desktop.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum VddState {
    #[default]
    NotInstalled,
    PackageDownloaded,
    DriverDisabledOrError,
    /// Driver running, virtual monitor not part of the desktop.
    Detached,
    /// Virtual monitor mirrors a physical one.
    DuplicatedOnPrimary,
    ExtendedActive,
}

impl VddState {
    pub const fn is_installed(self) -> bool {
        matches!(
            self,
            Self::Detached | Self::DuplicatedOnPrimary | Self::ExtendedActive
        )
    }

    pub const fn summary(self) -> &'static str {
        match self {
            Self::NotInstalled => {
                "Not installed. Install the driver to add a virtual second monitor."
            }
            Self::PackageDownloaded => "Driver downloaded but not installed yet.",
            Self::DriverDisabledOrError => {
                "Driver present but not running. Install again or check Device Manager."
            }
            Self::Detached => "Ready. It turns on when you send an app to the other PC.",
            Self::DuplicatedOnPrimary => {
                "Only mirroring your screen. This changes when you send an app to the other PC."
            }
            Self::ExtendedActive => {
                "On. Drag an app to the edge next to the other PC to use it there."
            }
        }
    }
}
