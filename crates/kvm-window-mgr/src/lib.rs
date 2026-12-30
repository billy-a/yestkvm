#[cfg(target_os = "windows")]
mod cursor_cover;
pub mod macos_logic;
pub mod mock;

#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(target_os = "macos")]
pub mod macos;

use kvm_core::{MonitorRect, StreamCursor, WindowId, WindowInfo};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Result of attempting to bring a target window to the foreground.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum FocusResult {
    Focused,
    /// Target belongs to an elevated (Administrator/UAC) process blocked by Windows UIPI.
    ElevatedDenied,
    /// macOS cross-Space focus transition is in progress asynchronously.
    CrossSpacePending,
    NotFound,
}

/// Normalized RGBA icon bitmap extracted from an OS window or executable.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IconBitmap {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl IconBitmap {
    /// Computes a stable SHA-256 digest over icon dimensions and RGBA pixels.
    pub fn sha256(&self) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(self.width.to_be_bytes());
        hasher.update(self.height.to_be_bytes());
        hasher.update(&self.rgba);
        hasher.finalize().into()
    }
}

/// Event emitted by an OS window watcher when foreground focus or window state changes.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum WindowChangeEvent {
    ForegroundChanged(WindowId),
    WindowListChanged,
}

/// Attributes evaluated by the 4-layer Alt+Tab window candidate filter.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct AltTabCandidateFlags {
    pub visible: bool,
    pub has_title: bool,
    pub matches_root_popup: bool,
    pub is_tool_window: bool,
    pub is_app_window: bool,
    pub is_no_activate: bool,
    pub cloaked: u32,
}

/// Applies the 4-layer Windows Alt+Tab eligibility filter (visibility, owner/popup chain,
/// tool/no-activate style, and DWM cloaking).
pub const fn passes_alt_tab_filter(flags: AltTabCandidateFlags) -> bool {
    flags.visible
        && flags.has_title
        && flags.matches_root_popup
        && (!flags.is_tool_window || flags.is_app_window)
        && !flags.is_no_activate
        && flags.cloaked == 0
}

/// Converts a top-down 32-bit BGRA bitmap into a `dst_size x dst_size` RGBA [`IconBitmap`].
pub fn bgra_to_rgba_scaled(
    bgra: &[u8],
    src_w: u32,
    src_h: u32,
    dst_size: u32,
) -> Option<IconBitmap> {
    if src_w == 0 || src_h == 0 || dst_size == 0 {
        return None;
    }
    let expected = (src_w as usize)
        .checked_mul(src_h as usize)?
        .checked_mul(4)?;
    if bgra.len() < expected {
        return None;
    }

    let mut rgba = bgra[..expected].to_vec();
    for px in rgba.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    let rgba = scale_rgba(&rgba, (src_w as usize, src_h as usize), dst_size as usize);

    Some(IconBitmap {
        width: dst_size,
        height: dst_size,
        rgba,
    })
}

/// Resizes an RGBA image to a square, averaging the source pixels under each new one.
/// `rgba` must hold `from.0 * from.1` pixels.
pub fn scale_rgba(rgba: &[u8], from: (usize, usize), side: usize) -> Vec<u8> {
    if from == (side, side) {
        return rgba.to_vec();
    }
    // Source cells covered by each new pixel on one axis, with how much of them.
    let spans = |len: usize| -> Vec<Vec<(usize, f32)>> {
        let step = len as f32 / side as f32;
        (0..side)
            .map(|i| {
                let (lo, hi) = (i as f32 * step, (i + 1) as f32 * step);
                (lo as usize..(hi.ceil() as usize).min(len))
                    .map(|cell| (cell, hi.min((cell + 1) as f32) - lo.max(cell as f32)))
                    .filter(|(_, weight)| *weight > 0.0)
                    .collect()
            })
            .collect()
    };
    let (columns, rows) = (spans(from.0), spans(from.1));
    let mut out = Vec::with_capacity(side * side * 4);
    for row in &rows {
        for column in &columns {
            // Weighted by alpha so see-through pixels do not darken the edges.
            let (mut color, mut alpha, mut area) = ([0f32; 3], 0f32, 0f32);
            for (y, high) in row {
                for (x, wide) in column {
                    let px = &rgba[(y * from.0 + x) * 4..][..4];
                    let weight = high * wide;
                    let a = weight * f32::from(px[3]);
                    for (sum, value) in color.iter_mut().zip(px) {
                        *sum += a * f32::from(*value);
                    }
                    alpha += a;
                    area += weight;
                }
            }
            out.extend(color.map(|sum| {
                if alpha > 0.0 {
                    (sum / alpha).round() as u8
                } else {
                    0
                }
            }));
            out.push((alpha / area).round() as u8);
        }
    }
    out
}

/// Computes aspect-ratio-preserving thumbnail dimensions fitting inside `max_w x max_h` (clamped `>= 16x16`).
pub fn compute_thumbnail_fit(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> Option<(u32, u32)> {
    if src_w == 0 || src_h == 0 || max_w == 0 || max_h == 0 {
        return None;
    }
    let scale_x = f64::from(max_w) / f64::from(src_w);
    let scale_y = f64::from(max_h) / f64::from(src_h);
    let scale = scale_x.min(scale_y).min(1.0);
    let dst_w = ((f64::from(src_w) * scale).round() as u32).clamp(16, max_w);
    let dst_h = ((f64::from(src_h) * scale).round() as u32).clamp(16, max_h);
    Some((dst_w, dst_h))
}

#[derive(Debug, Error)]
pub enum WindowMgrError {
    #[error("window manager backend error: {0}")]
    Backend(String),
}

/// OS-agnostic contract for enumerating active Alt+Tab windows, extracting icons, and focusing windows.
pub trait WindowManager: Send + Sync {
    fn list_windows(&self) -> Result<Vec<WindowInfo>, WindowMgrError>;

    fn extract_icon(&self, window_id: WindowId) -> Result<Option<IconBitmap>, WindowMgrError>;

    fn focus_window(&self, window_id: WindowId) -> Result<FocusResult, WindowMgrError>;

    /// Returns the screen-space center `(x, y)` of `window_id` for optional cursor warping.
    fn window_center(&self, _window_id: WindowId) -> Result<Option<(i32, i32)>, WindowMgrError> {
        Ok(None)
    }

    /// Enumerates attached displays with virtual desktop coordinates and DPI scaling.
    fn list_monitors(&self) -> Result<Vec<MonitorRect>, WindowMgrError> {
        Ok(Vec::new())
    }

    /// Captures a scaled live preview bitmap of `window_id` fitting inside `max_width x max_height`.
    fn capture_thumbnail(
        &self,
        _window_id: WindowId,
        _max_width: u32,
        _max_height: u32,
    ) -> Result<Option<IconBitmap>, WindowMgrError> {
        Ok(None)
    }

    /// Whether the lock screen or an administrator prompt is shown, where programs can't use the
    /// mouse and keyboard.
    fn input_blocked(&self) -> bool {
        false
    }

    /// Starts the time over after which Windows turns the screen off or goes to sleep.
    fn stay_awake(&self, _screen_too: bool) {}

    /// Queries current virtual-desktop cursor coordinates on the local OS.
    fn cursor_pos(&self) -> Option<(i32, i32)> {
        None
    }

    /// Hides the cursor while it is at `place`, where it waits for the mouse to come back from
    /// another PC. `None` shows it again.
    fn cover_cursor(&self, _place: Option<(i32, i32)>) {}

    /// The cursor currently shown on this PC.
    fn cursor_shape(&self) -> Option<StreamCursor> {
        None
    }

    /// Returns the window handle currently undergoing an OS move/size drag, if any.
    fn active_drag_window(&self) -> Option<WindowId> {
        None
    }

    /// Like [`Self::active_drag_window`], for windows that belong to this process.
    fn active_own_drag_window(&self) -> Option<WindowId> {
        None
    }

    /// Queries the screen-space `(x, y, width, height)` of `window_id`'s client area.
    fn window_client_rect(&self, _window_id: WindowId) -> Option<(i32, i32, i32, i32)> {
        None
    }

    /// Returns the full WGC-captured window frame rectangle (`DWMWA_EXTENDED_FRAME_BOUNDS`
    /// on Windows, falling back to `GetWindowRect` / `window_client_rect`).
    fn window_capture_rect(&self, window_id: WindowId) -> Option<(i32, i32, i32, i32)> {
        self.window_client_rect(window_id)
    }

    /// Returns `true` when `window_id` is currently the active OS foreground window.
    fn is_foreground_window(&self, _window_id: WindowId) -> bool {
        false
    }

    /// Aborts any active OS drag loop on `window_id` and clamps its frame back inside its monitor work area.
    fn cancel_drag_and_clamp(&self, _window_id: WindowId) {}

    /// Returns `true` when any physical mouse button (`Left`, `Right`, `Middle`, `X1`, `X2`) is pressed.
    fn any_mouse_button_held(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alt_tab_filter_rejects_cloaked_tool_and_popup_children() {
        let valid = AltTabCandidateFlags {
            visible: true,
            has_title: true,
            matches_root_popup: true,
            is_tool_window: false,
            is_app_window: false,
            is_no_activate: false,
            cloaked: 0,
        };
        assert!(passes_alt_tab_filter(valid));

        assert!(!passes_alt_tab_filter(AltTabCandidateFlags {
            cloaked: 1,
            ..valid
        }));
        assert!(!passes_alt_tab_filter(AltTabCandidateFlags {
            is_tool_window: true,
            ..valid
        }));
        assert!(passes_alt_tab_filter(AltTabCandidateFlags {
            is_tool_window: true,
            is_app_window: true,
            ..valid
        }));
        assert!(!passes_alt_tab_filter(AltTabCandidateFlags {
            is_no_activate: true,
            ..valid
        }));
        assert!(!passes_alt_tab_filter(AltTabCandidateFlags {
            matches_root_popup: false,
            ..valid
        }));
    }

    #[test]
    fn bgra_to_rgba_scaled_swaps_channels_and_resizes() {
        // 2x2 BGRA pixels: [B, G, R, A]
        let bgra = vec![
            10, 20, 30, 255, 40, 50, 60, 255, //
            70, 80, 90, 255, 100, 110, 120, 255,
        ];
        let scaled = bgra_to_rgba_scaled(&bgra, 2, 2, 4).unwrap();
        assert_eq!(scaled.width, 4);
        assert_eq!(scaled.height, 4);
        assert_eq!(scaled.rgba.len(), 4 * 4 * 4);
        assert_eq!(&scaled.rgba[0..4], &[30, 20, 10, 255]);
        assert_ne!(scaled.sha256(), [0u8; 32]);
    }

    #[test]
    fn scaling_down_averages_and_ignores_see_through_color() {
        let rgba = [
            [200, 0, 0, 255],
            [100, 0, 0, 255],
            [0, 250, 0, 0],
            [0, 250, 0, 0],
        ]
        .concat();
        assert_eq!(scale_rgba(&rgba, (2, 2), 1), [150, 0, 0, 128]);
        assert_eq!(scale_rgba(&rgba, (2, 2), 2), rgba);
    }

    #[test]
    fn compute_thumbnail_fit_preserves_aspect_and_bounds() {
        assert_eq!(
            compute_thumbnail_fit(1920, 1080, 204, 116),
            Some((204, 115))
        );
        assert_eq!(compute_thumbnail_fit(800, 1600, 204, 116), Some((58, 116)));
        assert_eq!(compute_thumbnail_fit(0, 1080, 204, 116), None);
    }
}
