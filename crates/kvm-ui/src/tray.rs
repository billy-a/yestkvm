//! Cross-platform system tray integration and procedural RGBA badge generator.

use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

/// Live connection state reflected on the taskbar tray badge color.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum TrayStatus {
    Standby,
    Connected,
    Controlling,
}

impl TrayStatus {
    const fn accent_rgba(self) -> [u8; 4] {
        match self {
            Self::Standby => [201, 160, 90, 255],      // Signature Gold
            Self::Connected => [78, 196, 212, 255],    // Teal Bright
            Self::Controlling => [251, 244, 228, 255], // Gold Soft
        }
    }

    const fn background_rgba(self) -> [u8; 4] {
        match self {
            Self::Standby => [17, 34, 38, 255],       // Deep Abyssal Teal
            Self::Connected => [18, 50, 58, 255],     // Dark Teal Soft
            Self::Controlling => [31, 138, 150, 255], // Signature Teal
        }
    }
}

/// User actions emitted from the taskbar tray icon or context menu.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum TrayAction {
    ToggleWindow,
    OpenSettings,
    OpenDiagnostics,
    ShowOverlay,
    SetUnifiedAltTab(bool),
    SetClipboard(bool),
    SetAutoDpi(bool),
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
    p2p_item: CheckMenuItem,
    quit_id: MenuId,
    last_status: std::cell::Cell<TrayStatus>,
    last_checks: std::cell::Cell<(bool, bool, bool)>,
    last_p2p: std::cell::Cell<(bool, bool)>,
}

/// Generates a crisp `size x size` RGBA tray badge tinted by [`TrayStatus`].
pub fn generate_tray_icon_rgba_for_status(size: u32, status: TrayStatus) -> Vec<u8> {
    let mut rgba = vec![0u8; (size as usize) * (size as usize) * 4];
    let center = (size as i32) / 2;
    let accent = status.accent_rgba();
    let tile_bg = status.background_rgba();

    for y in 0..size {
        for x in 0..size {
            let border = x < 2 || x >= size - 2 || y < 2 || y >= size - 2;
            let corner_cut = (x == 0 || x == size - 1) && (y == 0 || y == size - 1);
            // Stylized KVM dual-screen glyph inside the badge.
            let left_bar = (6..=8).contains(&x) && (7..size - 7).contains(&y);
            let upper_diag =
                (9..=22).contains(&x) && (y as i32 - (center - (x as i32 - 9) / 2)).abs() <= 1;
            let lower_diag =
                (9..=22).contains(&x) && (y as i32 - (center + (x as i32 - 9) / 2)).abs() <= 1;
            let right_node =
                (22..=25).contains(&x) && ((center - 6)..=(center + 6)).contains(&(y as i32));

            let pixel = if corner_cut {
                [0, 0, 0, 0]
            } else if border || left_bar || upper_diag || lower_diag || right_node {
                accent
            } else {
                tile_bg
            };

            let idx = ((y * size + x) as usize) * 4;
            rgba[idx..idx + 4].copy_from_slice(&pixel);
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

        let diag_label = if cfg!(target_os = "windows") {
            "Monitor && Diagnostics..."
        } else {
            "Monitor & Diagnostics..."
        };
        let open_settings = MenuItem::new("Open Control Center...", true, None);
        let open_diag = MenuItem::new(diag_label, true, None);
        let show_overlay = MenuItem::new("Preview Alt+Tab Switcher", true, None);
        let unified_item = CheckMenuItem::new("Unified Alt+Tab", true, true, None);
        let clipboard_item = CheckMenuItem::new("Shared Clipboard", true, true, None);
        let auto_dpi_item = CheckMenuItem::new("Auto DPI Mouse Scaling", true, false, None);
        let p2p_item = CheckMenuItem::new("Direct P2P Link (Wi-Fi Direct)", false, false, None);
        let quit = MenuItem::new("Quit yestkvm", true, None);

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
            &p2p_item,
            &PredefinedMenuItem::separator(),
            &quit,
        ])
        .map_err(|e| format!("append tray menu items: {e}"))?;

        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip("yestkvm — Standby (Click to Show/Hide)")
            .with_icon(icon)
            .build()
            .map_err(|e| format!("build system tray icon: {e}"))?;

        Ok(Self {
            tray,
            open_settings_id,
            open_diag_id,
            show_overlay_id,
            unified_item,
            clipboard_item,
            auto_dpi_item,
            p2p_item,
            quit_id,
            last_status: std::cell::Cell::new(TrayStatus::Standby),
            last_checks: std::cell::Cell::new((true, true, false)),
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
    ) {
        let next = (unified_alt_tab, clipboard_enabled, dpi_scaling_enabled);
        if self.last_checks.get() == next {
            return;
        }
        self.last_checks.set(next);
        self.unified_item.set_checked(unified_alt_tab);
        self.clipboard_item.set_checked(clipboard_enabled);
        self.auto_dpi_item.set_checked(dpi_scaling_enabled);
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

        while let Ok(event) = MenuEvent::receiver().try_recv() {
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
        let pixels = generate_tray_icon_rgba(32);
        assert_eq!(pixels.len(), 32 * 32 * 4);
        let teal_bg_count = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| **px == [17, 34, 38, 255])
            .count();
        assert!(teal_bg_count > 100);
        let gold_glyph_count = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| **px == [201, 160, 90, 255])
            .count();
        assert!(gold_glyph_count > 100);

        let connected = generate_tray_icon_rgba_for_status(32, TrayStatus::Connected);
        assert!(connected.as_chunks::<4>().0.contains(&[78, 196, 212, 255]));
    }
}
