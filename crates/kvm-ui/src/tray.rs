//! Cross-platform system tray integration and embedded Y-Bridge brand icon loader.

use std::io::Cursor;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

const BRAND_LOGO_LIGHT_PNG: &[u8] = include_bytes!("../assets/yest-logo-light.png");
#[cfg(any(target_os = "windows", test))]
const BRAND_LOGO_LIGHT_SMALL_PNG: &[u8] = include_bytes!("../assets/yest-logo-light-32.png");
const BRAND_LOGO_TRAY_PNG: &[u8] = include_bytes!("../assets/yest-logo-32.png");
#[cfg(any(target_os = "windows", test))]
const BRAND_APP_ICON_PNG: &[u8] = include_bytes!("../assets/yest-app-icon-48.png");

/// Live connection state reflected by an optional status dot on the standalone Y-Bridge tray icon.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum TrayStatus {
    Standby,
    Connected,
    Controlling,
}

impl TrayStatus {
    const fn status_dot_rgba(self) -> Option<[u8; 4]> {
        match self {
            Self::Standby => None,
            Self::Connected => Some([22, 163, 74, 255]), // Emerald indicator
            Self::Controlling => Some([34, 181, 186, 255]), // Bright teal indicator
        }
    }
}

fn decode_embedded_png_rgba(png_bytes: &[u8]) -> (u32, u32, Vec<u8>) {
    let mut decoder = png::Decoder::new(Cursor::new(png_bytes));
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::STRIP_16 | png::Transformations::ALPHA,
    );
    let mut reader = decoder
        .read_info()
        .expect("decode embedded brand PNG header");
    let output_len = reader
        .output_buffer_size()
        .expect("embedded brand PNG buffer size");
    let mut buf = vec![0u8; output_len];
    let info = reader
        .next_frame(&mut buf)
        .expect("decode embedded brand PNG frame");
    buf.truncate(info.buffer_size());

    let rgba = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => {
            let mut expanded = Vec::with_capacity((info.width * info.height * 4) as usize);
            for chunk in buf.as_chunks::<3>().0 {
                expanded.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
            }
            expanded
        }
        png::ColorType::GrayscaleAlpha => {
            let mut expanded = Vec::with_capacity((info.width * info.height * 4) as usize);
            for chunk in buf.as_chunks::<2>().0 {
                expanded.extend_from_slice(&[chunk[0], chunk[0], chunk[0], chunk[1]]);
            }
            expanded
        }
        png::ColorType::Grayscale => {
            let mut expanded = Vec::with_capacity((info.width * info.height * 4) as usize);
            for &g in &buf {
                expanded.extend_from_slice(&[g, g, g, 255]);
            }
            expanded
        }
        other => panic!("unsupported embedded PNG color type: {other:?}"),
    };
    (info.width, info.height, rgba)
}

fn resize_rgba_nearest(src: &[u8], sw: u32, sh: u32, tw: u32, th: u32) -> Vec<u8> {
    if sw == tw && sh == th {
        return src.to_vec();
    }
    let mut out = vec![0u8; (tw as usize) * (th as usize) * 4];
    for y in 0..th {
        let sy = ((y as u64 * sh as u64) / th as u64).min(sh.saturating_sub(1) as u64) as u32;
        for x in 0..tw {
            let sx = ((x as u64 * sw as u64) / tw as u64).min(sw.saturating_sub(1) as u64) as u32;
            let src_idx = ((sy * sw + sx) as usize) * 4;
            let dst_idx = ((y * tw + x) as usize) * 4;
            out[dst_idx..dst_idx + 4].copy_from_slice(&src[src_idx..src_idx + 4]);
        }
    }
    out
}

/// Decodes the embedded light-background Y-Bridge brand logo (`96x96` RGBA8).
pub fn load_brand_logo_light_rgba() -> (u32, u32, Vec<u8>) {
    decode_embedded_png_rgba(BRAND_LOGO_LIGHT_PNG)
}

/// Decodes the embedded light-background Y-Bridge titlebar icon (`32x32` RGBA8).
#[cfg(any(target_os = "windows", test))]
pub fn load_brand_logo_light_small_rgba() -> (u32, u32, Vec<u8>) {
    decode_embedded_png_rgba(BRAND_LOGO_LIGHT_SMALL_PNG)
}

/// Decodes the embedded Y-Bridge rounded-squircle desktop app icon (`48x48` RGBA8).
#[cfg(any(target_os = "windows", test))]
pub fn load_brand_app_icon_rgba() -> (u32, u32, Vec<u8>) {
    decode_embedded_png_rgba(BRAND_APP_ICON_PNG)
}

/// User actions emitted from the taskbar tray icon or context menu.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum TrayAction {
    ToggleWindow,
    OpenSettings,
    OpenDiagnostics,
    /// Shows the newer version, or looks for one.
    Update,
    ShowOverlay,
    SetUnifiedAltTab(bool),
    SetClipboard(bool),
    SetAutoDpi(bool),
    SetCursorLocked(bool),
    SetDirectP2p(bool),
    Quit,
}

/// Active tray icon and menu handle kept alive on the UI thread.
pub struct TrayHandle {
    tray: TrayIcon,
    open_settings_id: MenuId,
    open_diag_id: MenuId,
    show_overlay_id: MenuId,
    unified_item: CheckMenuItem,
    clipboard_item: CheckMenuItem,
    auto_dpi_item: CheckMenuItem,
    cursor_lock_item: CheckMenuItem,
    p2p_item: CheckMenuItem,
    update_item: MenuItem,
    quit_id: MenuId,
    last_status: std::cell::Cell<TrayStatus>,
    last_checks: std::cell::Cell<(bool, bool, bool, bool)>,
    last_p2p: std::cell::Cell<(bool, bool)>,
}

/// Generates a crisp `size x size` RGBA tray icon from the standalone Y-Bridge mark,
/// adding a subtle bottom-right status dot when actively connected or controlling.
pub fn generate_tray_icon_rgba_for_status(size: u32, status: TrayStatus) -> Vec<u8> {
    let (sw, sh, decoded) = decode_embedded_png_rgba(BRAND_LOGO_TRAY_PNG);
    let mut rgba = resize_rgba_nearest(&decoded, sw, sh, size.max(1), size.max(1));

    if let Some(dot) = status.status_dot_rgba()
        && size >= 16
    {
        let scale = size as f32 / 32.0;
        let cx = 25.0 * scale;
        let cy = 25.0 * scale;
        let inner_r = 3.2 * scale;
        let outer_r = 4.3 * scale;
        let halo = [24, 40, 44, 255];

        for y in 0..size {
            for x in 0..size {
                let dx = x as f32 + 0.5 - cx;
                let dy = y as f32 + 0.5 - cy;
                let dist = (dx * dx + dy * dy).sqrt();
                let idx = ((y * size + x) as usize) * 4;
                if dist <= inner_r {
                    rgba[idx..idx + 4].copy_from_slice(&dot);
                } else if dist <= outer_r {
                    rgba[idx..idx + 4].copy_from_slice(&halo);
                }
            }
        }
    }
    rgba
}

/// Generates the default standby `size x size` RGBA tray badge.
pub fn generate_tray_icon_rgba(size: u32) -> Vec<u8> {
    generate_tray_icon_rgba_for_status(size, TrayStatus::Standby)
}

impl TrayHandle {
    pub fn create() -> Result<Self, String> {
        let icon_rgba = generate_tray_icon_rgba(32);
        let icon = Icon::from_rgba(icon_rgba, 32, 32)
            .map_err(|e| format!("construct tray icon bitmap: {e}"))?;

        let open_settings = MenuItem::new("Open Yest KVM...", true, None);
        let open_diag = MenuItem::new("Diagnostics...", true, None);
        let show_overlay = MenuItem::new("Preview Alt+Tab Switcher", true, None);
        let unified_item = CheckMenuItem::new("Unified Alt+Tab", true, false, None);
        let clipboard_item = CheckMenuItem::new("Shared Clipboard", true, true, None);
        let auto_dpi_item = CheckMenuItem::new("Auto DPI Mouse Scaling", true, false, None);
        let cursor_lock_item = CheckMenuItem::new("Lock Cursor to This PC", true, false, None);
        let p2p_item = CheckMenuItem::new("Direct Wi-Fi P2P Link", false, false, None);
        let update_item = MenuItem::new("Check for Updates", true, None);
        let quit = MenuItem::new("Quit Yest KVM", true, None);

        let open_settings_id = open_settings.id().clone();
        let open_diag_id = open_diag.id().clone();
        let show_overlay_id = show_overlay.id().clone();
        let quit_id = quit.id().clone();

        let menu = Menu::new();
        menu.append_items(&[
            &open_settings,
            &open_diag,
            &show_overlay,
            &PredefinedMenuItem::separator(),
            &unified_item,
            &clipboard_item,
            &auto_dpi_item,
            &cursor_lock_item,
            &p2p_item,
            &PredefinedMenuItem::separator(),
            &update_item,
            &quit,
        ])
        .map_err(|e| format!("append tray menu items: {e}"))?;

        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip("Yest KVM (Standby, click to show)")
            .with_icon(icon)
            .build()
            .map_err(|e| format!("build system tray icon: {e}"))?;
        #[cfg(target_os = "windows")]
        crate::win32_overlay::watch_notice_clicks(tray.window_handle() as isize);

        Ok(Self {
            tray,
            open_settings_id,
            open_diag_id,
            show_overlay_id,
            unified_item,
            clipboard_item,
            auto_dpi_item,
            cursor_lock_item,
            p2p_item,
            update_item,
            quit_id,
            last_status: std::cell::Cell::new(TrayStatus::Standby),
            last_checks: std::cell::Cell::new((false, true, false, false)),
            last_p2p: std::cell::Cell::new((false, false)),
        })
    }

    /// Updates tray icon badge tint and hover tooltip when connection/focus state changes.
    pub fn set_status(&self, status: TrayStatus, tooltip: &str) {
        if self.last_status.get() != status {
            self.last_status.set(status);
            let rgba = generate_tray_icon_rgba_for_status(32, status);
            if let Ok(icon) = Icon::from_rgba(rgba, 32, 32) {
                let _ = self.tray.set_icon(Some(icon));
            }
        }
        let _ = self.tray.set_tooltip(Some(tooltip));
    }

    /// Updates native checkmarks on tray toggle items when daemon settings change.
    pub fn sync_checks(
        &self,
        unified_alt_tab: bool,
        clipboard_enabled: bool,
        dpi_scaling_enabled: bool,
        cursor_locked: bool,
    ) {
        let next = (
            unified_alt_tab,
            clipboard_enabled,
            dpi_scaling_enabled,
            cursor_locked,
        );
        if self.last_checks.get() == next {
            return;
        }
        self.last_checks.set(next);
        self.unified_item.set_checked(unified_alt_tab);
        self.clipboard_item.set_checked(clipboard_enabled);
        self.auto_dpi_item.set_checked(dpi_scaling_enabled);
        self.cursor_lock_item.set_checked(cursor_locked);
    }

    #[cfg(target_os = "windows")]
    pub fn window(&self) -> isize {
        self.tray.window_handle() as isize
    }

    /// Adds the icon again if Windows did not take it at the start.
    pub fn bring_back(&self) {
        #[cfg(target_os = "windows")]
        if crate::win32_overlay::bring_back_tray_icon(self.window()) {
            tracing::debug!("added the tray icon again");
        }
    }

    /// Offers a newer version in the menu and, when `notify` is set, in a Windows notification.
    pub fn offer_update(&self, version: &str, notify: bool) {
        self.update_item.set_text(format!("Update to {version}..."));
        #[cfg(target_os = "windows")]
        if notify {
            crate::win32_overlay::show_tray_notice(
                self.window(),
                &format!("Yest KVM {version} is available"),
                "Click here to update.",
            );
        }
        #[cfg(not(target_os = "windows"))]
        let _ = notify;
    }

    /// Enables/disables and checks the Direct P2P menu item based on dual-PC hardware support.
    pub fn sync_p2p(&self, can_toggle: bool, checked: bool) {
        let next = (can_toggle, checked);
        if self.last_p2p.get() == next {
            return;
        }
        self.last_p2p.set(next);
        self.p2p_item.set_enabled(can_toggle);
        self.p2p_item.set_checked(checked);
    }

    /// Polls pending tray clicks and menu selections without blocking the Slint UI loop.
    pub fn poll_action(&self) -> Option<TrayAction> {
        while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
            match ev {
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
                | TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                } => return Some(TrayAction::ToggleWindow),
                _ => {}
            }
        }

        #[cfg(target_os = "windows")]
        if crate::win32_overlay::take_notice_click() {
            return Some(TrayAction::Update);
        }

        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == *self.update_item.id() {
                return Some(TrayAction::Update);
            }
            if event.id == self.open_settings_id {
                return Some(TrayAction::OpenSettings);
            }
            if event.id == self.open_diag_id {
                return Some(TrayAction::OpenDiagnostics);
            }
            if event.id == self.show_overlay_id {
                return Some(TrayAction::ShowOverlay);
            }
            if event.id == *self.unified_item.id() {
                let checked = self.unified_item.is_checked();
                let mut cur = self.last_checks.get();
                cur.0 = checked;
                self.last_checks.set(cur);
                return Some(TrayAction::SetUnifiedAltTab(checked));
            }
            if event.id == *self.clipboard_item.id() {
                let checked = self.clipboard_item.is_checked();
                let mut cur = self.last_checks.get();
                cur.1 = checked;
                self.last_checks.set(cur);
                return Some(TrayAction::SetClipboard(checked));
            }
            if event.id == *self.auto_dpi_item.id() {
                let checked = self.auto_dpi_item.is_checked();
                let mut cur = self.last_checks.get();
                cur.2 = checked;
                self.last_checks.set(cur);
                return Some(TrayAction::SetAutoDpi(checked));
            }
            if event.id == *self.cursor_lock_item.id() {
                let checked = self.cursor_lock_item.is_checked();
                let mut cur = self.last_checks.get();
                cur.3 = checked;
                self.last_checks.set(cur);
                return Some(TrayAction::SetCursorLocked(checked));
            }
            if event.id == *self.p2p_item.id() {
                let checked = self.p2p_item.is_checked();
                let cur = self.last_p2p.get();
                self.last_p2p.set((cur.0, checked));
                return Some(TrayAction::SetDirectP2p(checked));
            }
            if event.id == self.quit_id {
                return Some(TrayAction::Quit);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_icon_rgba_generates_non_empty_32x32_badge() {
        let (lw, lh, light_logo) = load_brand_logo_light_rgba();
        assert_eq!((lw, lh), (96, 96));
        assert!(
            light_logo
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| px[3] >= 250 && px[0] == 22 && px[1] == 124 && px[2] == 128)
        );
        assert!(
            light_logo
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| px[3] >= 250 && px[0] == 32 && px[1] == 39 && px[2] == 43)
        );

        let (sw, sh, small_logo) = load_brand_logo_light_small_rgba();
        assert_eq!((sw, sh), (32, 32));
        assert!(
            small_logo
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| px[3] >= 240 && px[0] == 22 && px[1] == 124 && px[2] == 128)
        );
        assert!(
            small_logo
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| px[3] >= 240 && px[0] == 32 && px[1] == 39 && px[2] == 43)
        );

        let (aw, ah, app_icon) = load_brand_app_icon_rgba();
        assert_eq!((aw, ah), (48, 48));
        assert!(
            app_icon
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| px == &[255, 255, 255, 255])
        );
        assert!(app_icon.as_chunks::<4>().0.iter().any(|px| {
            px[3] >= 240
                && (20..=26).contains(&px[0])
                && (120..=130).contains(&px[1])
                && (124..=134).contains(&px[2])
        }));

        let pixels = generate_tray_icon_rgba(32);
        assert_eq!(pixels.len(), 32 * 32 * 4);
        let teal_count = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[3] > 200 && px[1] > px[0] && px[2] > px[0])
            .count();
        assert!(teal_count > 50);
        let transparent_count = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[3] == 0)
            .count();
        assert!(transparent_count > 100);

        let connected = generate_tray_icon_rgba_for_status(32, TrayStatus::Connected);
        assert!(connected.as_chunks::<4>().0.contains(&[22, 163, 74, 255]));
    }
}
