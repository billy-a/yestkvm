//! Cross-platform system tray integration and procedural RGBA badge generator.

use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

/// User actions emitted from the system tray context menu.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum TrayAction {
    OpenSettings,
    ShowOverlay,
    ToggleClipboard,
    Quit,
}

/// Active tray icon and menu handle kept alive on the UI thread.
pub struct TrayHandle {
    _tray: TrayIcon,
    open_settings_id: MenuId,
    show_overlay_id: MenuId,
    toggle_clipboard_id: MenuId,
    quit_id: MenuId,
}

/// Generates a crisp `size x size` RGBA tray badge (`#1c1917` tile + `#f59e0b` border & KVM emblem).
pub fn generate_tray_icon_rgba(size: u32) -> Vec<u8> {
    let mut rgba = vec![0u8; (size as usize) * (size as usize) * 4];
    let center = (size as i32) / 2;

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
                [245, 158, 11, 255] // Amber-500
            } else {
                [28, 25, 23, 255] // Stone-900
            };

            let idx = ((y * size + x) as usize) * 4;
            rgba[idx..idx + 4].copy_from_slice(&pixel);
        }
    }
    rgba
}

impl TrayHandle {
    pub fn create() -> Result<Self, String> {
        let icon_rgba = generate_tray_icon_rgba(32);
        let icon = Icon::from_rgba(icon_rgba, 32, 32)
            .map_err(|e| format!("construct tray icon bitmap: {e}"))?;

        let open_settings = MenuItem::new("Open Settings...", true, None);
        let show_overlay = MenuItem::new("Show Unified Alt+Tab", true, None);
        let toggle_clipboard = MenuItem::new("Toggle Clipboard Sync", true, None);
        let quit = MenuItem::new("Quit yestkvm UI", true, None);

        let open_settings_id = open_settings.id().clone();
        let show_overlay_id = show_overlay.id().clone();
        let toggle_clipboard_id = toggle_clipboard.id().clone();
        let quit_id = quit.id().clone();

        let menu = Menu::new();
        menu.append_items(&[
            &open_settings,
            &show_overlay,
            &toggle_clipboard,
            &PredefinedMenuItem::separator(),
            &quit,
        ])
        .map_err(|e| format!("append tray menu items: {e}"))?;

        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("yestkvm — Open-Source Software KVM (GPL-3.0)")
            .with_icon(icon)
            .build()
            .map_err(|e| format!("build system tray icon: {e}"))?;

        Ok(Self {
            _tray: tray,
            open_settings_id,
            show_overlay_id,
            toggle_clipboard_id,
            quit_id,
        })
    }

    /// Polls pending tray menu clicks without blocking the Slint UI loop.
    pub fn poll_action(&self) -> Option<TrayAction> {
        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == self.open_settings_id {
                return Some(TrayAction::OpenSettings);
            }
            if event.id == self.show_overlay_id {
                return Some(TrayAction::ShowOverlay);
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
    }
}
