//! Cross-platform system tray integration and procedural RGBA badge generator.

use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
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
            Self::Standby => [245, 158, 11, 255],     // Amber
            Self::Connected => [52, 211, 153, 255],   // Emerald
            Self::Controlling => [96, 205, 255, 255], // Fluent Blue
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
    ToggleUnifiedAltTab,
    ToggleClipboard,
    Quit,
}

/// Active tray icon and menu handle kept alive on the UI thread.
pub struct TrayHandle {
    tray: TrayIcon,
    open_settings_id: MenuId,
    open_diag_id: MenuId,
    show_overlay_id: MenuId,
    toggle_unified_id: MenuId,
    toggle_clipboard_id: MenuId,
    quit_id: MenuId,
    last_status: std::cell::Cell<TrayStatus>,
}

/// Generates a crisp `size x size` RGBA tray badge tinted by [`TrayStatus`].
pub fn generate_tray_icon_rgba_for_status(size: u32, status: TrayStatus) -> Vec<u8> {
    let mut rgba = vec![0u8; (size as usize) * (size as usize) * 4];
    let center = (size as i32) / 2;
    let accent = status.accent_rgba();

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
                [28, 25, 23, 255] // Stone-900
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

        let open_settings = MenuItem::new("Open Control Center...", true, None);
        let open_diag = MenuItem::new("Monitor & Diagnostics...", true, None);
        let show_overlay = MenuItem::new("Preview Alt+Tab Switcher", true, None);
        let toggle_unified = MenuItem::new("Toggle Unified Alt+Tab", true, None);
        let toggle_clipboard = MenuItem::new("Toggle Shared Clipboard", true, None);
        let quit = MenuItem::new("Quit yestkvm", true, None);

        let open_settings_id = open_settings.id().clone();
        let open_diag_id = open_diag.id().clone();
        let show_overlay_id = show_overlay.id().clone();
        let toggle_unified_id = toggle_unified.id().clone();
        let toggle_clipboard_id = toggle_clipboard.id().clone();
        let quit_id = quit.id().clone();

        let menu = Menu::new();
        menu.append_items(&[
            &open_settings,
            &open_diag,
            &show_overlay,
            &PredefinedMenuItem::separator(),
            &toggle_unified,
            &toggle_clipboard,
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
            toggle_unified_id,
            toggle_clipboard_id,
            quit_id,
            last_status: std::cell::Cell::new(TrayStatus::Standby),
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
            if event.id == self.toggle_unified_id {
                return Some(TrayAction::ToggleUnifiedAltTab);
            }
            if event.id == self.toggle_clipboard_id {
                return Some(TrayAction::ToggleClipboard);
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
        let amber_count = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| **px == [245, 158, 11, 255])
            .count();
        assert!(amber_count > 100);

        let connected = generate_tray_icon_rgba_for_status(32, TrayStatus::Connected);
        assert!(connected.as_chunks::<4>().0.contains(&[52, 211, 153, 255]));
    }
}
