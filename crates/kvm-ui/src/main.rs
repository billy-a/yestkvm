slint::include_modules!();

#[cfg(target_os = "windows")]
mod win32_overlay;

use kvm_core::WindowInfo;
use kvm_ipc::{
    DEFAULT_IPC_ENDPOINT, IpcClient, IpcRequest, IpcResponse, OverlayIpcEvent, OverlayWindowItem,
};
use raw_window_handle::HasWindowHandle;
use slint::{Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Default)]
struct UiCache {
    entries: Vec<OverlayWindowItem>,
    query: String,
    selected_index: usize,
    icons: HashMap<[u8; 32], (u32, u32, Vec<u8>)>,
}

fn rgba_to_slint_image(width: u32, height: u32, rgba: &[u8]) -> Option<Image> {
    let expected = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    if rgba.len() != expected || width == 0 || height == 0 {
        return None;
    }
    let buffer = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(rgba, width, height);
    Some(Image::from_rgba8(buffer))
}

fn item_to_window_entry(
    item: &OverlayWindowItem,
    icons: &HashMap<[u8; 32], (u32, u32, Vec<u8>)>,
) -> WindowEntry {
    let maybe_img = item
        .icon_hash
        .as_ref()
        .and_then(|hash| icons.get(hash))
        .and_then(|(w, h, rgba)| rgba_to_slint_image(*w, *h, rgba));

    let (icon, has_icon) = match maybe_img {
        Some(img) => (img, true),
        None => (Image::default(), false),
    };

    WindowEntry {
        app_name: item.app_name.as_str().into(),
        title: item.title.as_str().into(),
        peer_name: item.peer_name.as_str().into(),
        uipi_protected: item.is_elevated,
        icon,
        has_icon,
    }
}

fn info_to_window_entry(info: &WindowInfo) -> WindowEntry {
    item_to_window_entry(&OverlayWindowItem::from(info), &HashMap::new())
}

fn apply_ui_snapshot(ui: &UnifiedOverlay, cache: &UiCache) {
    let model = Rc::new(VecModel::from(
        cache
            .entries
            .iter()
            .map(|item| item_to_window_entry(item, &cache.icons))
            .collect::<Vec<_>>(),
    ));
    ui.set_search_query(cache.query.as_str().into());
    ui.set_entries(ModelRc::from(model));
    ui.set_selected_index(cache.selected_index as i32);
}

fn verify_headless_self_check() {
    let info = WindowInfo {
        peer_id: kvm_core::PeerId::from_bytes([1u8; 32]),
        peer_name: "Local".into(),
        window_id: kvm_core::WindowId(1),
        app_name: "yestkvm".into(),
        title: format!("Pre-Warmed Overlay Check ({DEFAULT_IPC_ENDPOINT})"),
        icon_hash: None,
        is_elevated: false,
        last_active_ms: 0,
    };
    let entry = info_to_window_entry(&info);
    assert_eq!(entry.app_name, "yestkvm");
    let _check_trait: fn(
        &slint::WindowHandle,
    ) -> Result<
        raw_window_handle::WindowHandle<'_>,
        raw_window_handle::HandleError,
    > = HasWindowHandle::window_handle;
    println!("yestkvm-ui {VERSION} self-check ok (ipc={DEFAULT_IPC_ENDPOINT})");
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("yestkvm-ui {VERSION}");
        return;
    }
    if args.iter().any(|a| a == "--check") {
        verify_headless_self_check();
        return;
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    #[cfg(target_os = "windows")]
    win32_overlay::enable_per_monitor_dpi_awareness();

    // Pre-warm hidden overlay window once at startup so Alt+Tab popups render in <16 ms.
    let overlay = UnifiedOverlay::new().expect("initialize Slint UnifiedOverlay window");
    let _ = overlay.show();

    #[cfg(target_os = "windows")]
    let native_hwnd = win32_overlay::extract_hwnd(overlay.window());
    #[cfg(target_os = "windows")]
    if let Some(hwnd) = native_hwnd {
        win32_overlay::configure_non_activating_overlay(hwnd);
        win32_overlay::hide_overlay(hwnd);
    }
    #[cfg(not(target_os = "windows"))]
    let _ = overlay.hide();

    let cache = Arc::new(Mutex::new(UiCache::default()));
    let weak_ui = overlay.as_weak();
    let cache_bg = Arc::clone(&cache);

    std::thread::Builder::new()
        .name("yestkvm-ui-ipc".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build UI IPC runtime");
            rt.block_on(async move {
                loop {
                    match IpcClient::connect(DEFAULT_IPC_ENDPOINT).await {
                        Ok(mut client) => {
                            if client
                                .send_only(&IpcRequest::SubscribeOverlay)
                                .await
                                .is_err()
                            {
                                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                                continue;
                            }
                            while let Ok(IpcResponse::OverlayEvent(event)) =
                                client.recv_response().await
                            {
                                let cache_ref = Arc::clone(&cache_bg);
                                let weak = weak_ui.clone();
                                let _ = slint::invoke_from_event_loop(move || {
                                    let Some(ui) = weak.upgrade() else {
                                        return;
                                    };
                                    let mut guard = cache_ref.lock().expect("ui cache mutex");
                                    match event {
                                        OverlayIpcEvent::Show {
                                            query,
                                            selected_index,
                                            entries,
                                        } => {
                                            guard.query = query;
                                            guard.selected_index = selected_index;
                                            guard.entries = entries;
                                            apply_ui_snapshot(&ui, &guard);
                                            #[cfg(target_os = "windows")]
                                            if let Some(hwnd) =
                                                win32_overlay::extract_hwnd(ui.window())
                                            {
                                                let ms =
                                                    win32_overlay::show_overlay_on_active_monitor(
                                                        hwnd, 680, 440,
                                                    );
                                                ui.set_latency_text(format!("{ms:.2} ms").into());
                                            }
                                            #[cfg(not(target_os = "windows"))]
                                            {
                                                let _ = ui.show();
                                            }
                                        }
                                        OverlayIpcEvent::Update {
                                            query,
                                            selected_index,
                                            entries,
                                        } => {
                                            guard.query = query;
                                            guard.selected_index = selected_index;
                                            guard.entries = entries;
                                            apply_ui_snapshot(&ui, &guard);
                                        }
                                        OverlayIpcEvent::IconLoaded {
                                            hash,
                                            width,
                                            height,
                                            rgba,
                                        } => {
                                            guard.icons.insert(hash, (width, height, rgba));
                                            if !guard.entries.is_empty() {
                                                apply_ui_snapshot(&ui, &guard);
                                            }
                                        }
                                        OverlayIpcEvent::Hide => {
                                            #[cfg(target_os = "windows")]
                                            if let Some(hwnd) =
                                                win32_overlay::extract_hwnd(ui.window())
                                            {
                                                win32_overlay::hide_overlay(hwnd);
                                            }
                                            #[cfg(not(target_os = "windows"))]
                                            {
                                                let _ = ui.hide();
                                            }
                                        }
                                    }
                                });
                            }
                        }
                        Err(err) => {
                            tracing::debug!(%err, "waiting for yestkvm-daemon IPC endpoint");
                            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                        }
                    }
                }
            });
        })
        .expect("spawn UI IPC thread");

    overlay.on_cancelled({
        let weak = overlay.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() {
                #[cfg(target_os = "windows")]
                if let Some(hwnd) = win32_overlay::extract_hwnd(ui.window()) {
                    win32_overlay::hide_overlay(hwnd);
                    return;
                }
                let _ = ui.hide();
            }
        }
    });

    slint::run_event_loop_until_quit().expect("run Slint event loop");
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_core::{PeerId, WindowId};

    #[test]
    fn maps_window_info_to_slint_entry() {
        let info = WindowInfo {
            peer_id: PeerId::from_bytes([2u8; 32]),
            peer_name: "Laptop".into(),
            window_id: WindowId(42),
            app_name: "Terminal".into(),
            title: "cargo test".into(),
            icon_hash: None,
            is_elevated: true,
            last_active_ms: 99,
        };
        let entry = info_to_window_entry(&info);
        assert_eq!(entry.app_name, "Terminal");
        assert_eq!(entry.peer_name, "Laptop");
        assert!(entry.uipi_protected);
        assert!(!entry.has_icon);
        assert!(!DEFAULT_IPC_ENDPOINT.is_empty());
    }

    #[test]
    fn item_with_cached_icon_populates_slint_image() {
        let hash = [9u8; 32];
        let mut icons = HashMap::new();
        icons.insert(hash, (2, 2, vec![255u8; 2 * 2 * 4]));
        let item = OverlayWindowItem {
            peer_id: PeerId::from_bytes([1u8; 32]),
            peer_name: "PC-1".into(),
            window_id: WindowId(7),
            app_name: "Code".into(),
            title: "lib.rs".into(),
            icon_hash: Some(hash),
            is_elevated: false,
        };
        let entry = item_to_window_entry(&item, &icons);
        assert!(entry.has_icon);
        assert_eq!(entry.icon.size().width, 2);
        assert_eq!(entry.icon.size().height, 2);
    }
}
