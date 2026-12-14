#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

slint::include_modules!();

mod tray;
#[cfg(target_os = "windows")]
mod win32_overlay;

use kvm_core::{PeerId, ScreenEdge, WindowId, WindowInfo};
use kvm_ipc::{
    DEFAULT_IPC_ENDPOINT, IpcClient, IpcRequest, IpcResponse, OverlayIpcEvent, OverlayWindowItem,
    SetupStateSnapshot,
};
use raw_window_handle::HasWindowHandle;
use slint::{
    CloseRequestResponse, ComponentHandle, Image, ModelRc, Rgba8Pixel, SharedPixelBuffer,
    SharedString, VecModel,
};
use std::collections::HashMap;
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use tray::TrayAction;

const VERSION: &str = env!("CARGO_PKG_VERSION");

enum UiCommand {
    RefreshSetupState,
    SetClipboardEnabled(bool),
    SetUnifiedAltTab(bool),
    ConnectPeer(String),
    DisconnectPeer,
    RespondPairing {
        peer_id: PeerId,
        approve: bool,
    },
    UnpairPeer(String),
    SetQuickEdge(ScreenEdge),
    FocusWindow {
        peer_id: PeerId,
        window_id: WindowId,
    },
    FetchOverlayWindows,
}

#[derive(Default)]
struct UiCache {
    entries: Vec<OverlayWindowItem>,
    query: String,
    selected_index: usize,
    window_start: usize,
    icons: HashMap<[u8; 32], (u32, u32, Vec<u8>)>,
    local_peer_id: Option<PeerId>,
    latest_setup: Option<SetupStateSnapshot>,
    last_incoming_code: Option<String>,
    last_error_seen: Option<String>,
    banner_expires_at: Option<std::time::Instant>,
}

const OVERLAY_MAX_VISIBLE: usize = 8;

fn app_initial(app_name: &str) -> String {
    app_name
        .trim()
        .chars()
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_ascii_uppercase().to_string())
        .unwrap_or_else(|| "W".into())
}

fn compute_overlay_height(visible_rows: usize, has_query: bool) -> i32 {
    let card_rows = if visible_rows > 4 { 2 } else { 1 };
    let query_band = if has_query { 46 } else { 0 };
    68 + query_band + card_rows * 138
}

fn slice_overlay_window(
    entries: &[OverlayWindowItem],
    selected: usize,
    max_visible: usize,
) -> (usize, &[OverlayWindowItem], usize) {
    if entries.is_empty() || max_visible == 0 {
        return (0, &[], 0);
    }
    let clamped_sel = selected.min(entries.len() - 1);
    let limit = max_visible.min(entries.len());
    let half = limit / 2;
    let max_start = entries.len().saturating_sub(limit);
    let start = clamped_sel.saturating_sub(half).min(max_start);
    let end = start + limit;
    (start, &entries[start..end], clamped_sel - start)
}

fn parse_quick_edge(raw: &str) -> Option<ScreenEdge> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "left" => Some(ScreenEdge::Left),
        "right" => Some(ScreenEdge::Right),
        "top" => Some(ScreenEdge::Top),
        "bottom" => Some(ScreenEdge::Bottom),
        _ => None,
    }
}

fn format_local_address_badge(display_name: &str, ips: &[String], listen_port: u16) -> String {
    let primary_ip = ips.first().map(String::as_str).unwrap_or("127.0.0.1");
    format!("{display_name} • {primary_ip}:{listen_port}")
}

fn edge_label(edge: ScreenEdge) -> &'static str {
    match edge {
        ScreenEdge::Left => "Left",
        ScreenEdge::Right => "Right",
        ScreenEdge::Top => "Top",
        ScreenEdge::Bottom => "Bottom",
    }
}

async fn ensure_daemon_running(child_slot: &Arc<Mutex<Option<Child>>>) -> Result<(), String> {
    if IpcClient::connect(DEFAULT_IPC_ENDPOINT).await.is_ok() {
        return Ok(());
    }

    #[cfg(windows)]
    let bin_name = "yestkvm-daemon.exe";
    #[cfg(not(windows))]
    let bin_name = "yestkvm-daemon";

    let daemon_path = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(bin_name)))
        .filter(|path| path.exists())
        .unwrap_or_else(|| std::path::PathBuf::from(bin_name));

    let mut cmd = Command::new(&daemon_path);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to launch {}: {e}", daemon_path.display()))?;
    *child_slot.lock().expect("daemon child mutex") = Some(child);

    for _ in 0..20 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        if IpcClient::connect(DEFAULT_IPC_ENDPOINT).await.is_ok() {
            return Ok(());
        }
    }
    Err("Started background daemon, waiting for IPC readiness...".into())
}

fn open_system_network_settings() {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = Command::new("cmd")
            .args(["/C", "start", "", "ms-settings:network-status"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open")
            .arg("x-apple.systempreferences:com.apple.Network-Settings.extension")
            .spawn();
    }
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
    local_peer_id: Option<PeerId>,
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
        is_local: local_peer_id.is_some_and(|id| id == item.peer_id),
        initial: app_initial(&item.app_name).into(),
        uipi_protected: item.is_elevated,
        icon,
        has_icon,
    }
}

fn info_to_window_entry(info: &WindowInfo) -> WindowEntry {
    item_to_window_entry(&OverlayWindowItem::from(info), &HashMap::new(), None)
}

fn apply_ui_snapshot(ui: &UnifiedOverlay, cache: &mut UiCache) -> usize {
    let total = cache.entries.len();
    let local_peer_id = cache.local_peer_id;
    let (start, visible_slice, rel_selected) =
        slice_overlay_window(&cache.entries, cache.selected_index, OVERLAY_MAX_VISIBLE);
    let visible_len = visible_slice.len();
    let all_entries: Vec<WindowEntry> = visible_slice
        .iter()
        .map(|item| item_to_window_entry(item, &cache.icons, local_peer_id))
        .collect();
    let split_idx = all_entries.len().min(4);
    let first_row: Vec<WindowEntry> = all_entries[..split_idx].to_vec();
    let second_row: Vec<WindowEntry> = all_entries[split_idx..].to_vec();
    cache.window_start = start;

    let count_text = if total == 0 {
        String::new()
    } else if total <= OVERLAY_MAX_VISIBLE {
        format!("{total} window{}", if total == 1 { "" } else { "s" })
    } else {
        format!("Showing {}–{} of {total}", start + 1, start + visible_len)
    };

    ui.set_search_query(cache.query.as_str().into());
    ui.set_row1(ModelRc::from(Rc::new(VecModel::from(first_row))));
    ui.set_row2(ModelRc::from(Rc::new(VecModel::from(second_row))));
    ui.set_selected_index(rel_selected as i32);
    ui.set_count_text(count_text.into());
    visible_len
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
    assert_eq!(tray::generate_tray_icon_rgba(32).len(), 32 * 32 * 4);
    println!("yestkvm-ui {VERSION} self-check ok (ipc={DEFAULT_IPC_ENDPOINT})");
}

fn apply_setup_snapshot(s: &SettingsWindow, snap: &SetupStateSnapshot, cache: &mut UiCache) {
    cache.local_peer_id = Some(snap.local_peer_id);
    s.set_version_text(format!("v{VERSION}").into());
    s.set_status_text(snap.connection_status.as_str().into());
    s.set_peer_name(snap.display_name.as_str().into());
    s.set_local_address_text(
        format_local_address_badge(&snap.display_name, &snap.local_addresses, snap.listen_port)
            .into(),
    );
    s.set_network_profile(snap.network_profile.as_str().into());
    s.set_ports_text(format!("TCP {} / UDP {}", snap.listen_port, snap.udp_port).into());
    s.set_clipboard_enabled(snap.clipboard_enabled);
    s.set_unified_alt_tab(snap.unified_alt_tab);
    s.set_has_connected_peer(snap.connected_peer.is_some());

    if let Some(pending) = &snap.pending_pairing {
        s.set_has_pending_pairing(true);
        s.set_pending_pairing_incoming(pending.incoming);
        s.set_pending_pairing_title(
            if pending.incoming {
                format!("Incoming pairing request from {}", pending.display_name)
            } else {
                format!("Connecting to {}", pending.display_name)
            }
            .into(),
        );
        s.set_pending_tofu_code(pending.tofu_code.as_str().into());
        if pending.incoming && cache.last_incoming_code.as_deref() != Some(&pending.tofu_code) {
            cache.last_incoming_code = Some(pending.tofu_code.clone());
            let _ = s.show();
        }
    } else {
        s.set_has_pending_pairing(false);
        s.set_pending_pairing_incoming(false);
        s.set_pending_pairing_title("".into());
        s.set_pending_tofu_code("".into());
        cache.last_incoming_code = None;
    }

    let discovered: Vec<DiscoveredPeerRow> = snap
        .discovered_peers
        .iter()
        .map(|d| DiscoveredPeerRow {
            name: d.display_name.as_str().into(),
            endpoint: d.endpoint.as_str().into(),
        })
        .collect();
    s.set_discovered_peers(ModelRc::from(Rc::new(VecModel::from(discovered))));

    let paired: Vec<PairedPeerRow> = snap
        .paired_peers
        .iter()
        .map(|p| PairedPeerRow {
            name: p.display_name.as_str().into(),
            peer_hex: p.peer_id.short_hex().into(),
            connected: p.connected,
        })
        .collect();
    s.set_paired_peers(ModelRc::from(Rc::new(VecModel::from(paired))));

    let monitor_rows: Vec<SharedString> = snap
        .monitors
        .iter()
        .map(|m| {
            format!(
                "[{}] {} {}x{} @ {},{} DPI={}%",
                m.peer_id.short_hex(),
                m.monitor.id,
                m.monitor.width,
                m.monitor.height,
                m.monitor.x,
                m.monitor.y,
                m.monitor.dpi_scale.0
            )
            .into()
        })
        .collect();
    s.set_monitors(ModelRc::from(Rc::new(VecModel::from(monitor_rows))));

    let active_edge = snap
        .links
        .iter()
        .find(|l| l.source_peer == snap.local_peer_id)
        .map(|l| edge_label(l.source_edge))
        .unwrap_or("");
    s.set_active_edge(active_edge.into());

    if snap.last_error.is_some() && snap.last_error != cache.last_error_seen {
        if let Some(err) = &snap.last_error {
            s.set_banner_message(err.as_str().into());
            s.set_banner_is_error(true);
            cache.banner_expires_at = None;
        }
        cache.last_error_seen = snap.last_error.clone();
    } else if snap.last_error.is_none() {
        cache.last_error_seen = None;
        if !s.get_banner_is_error()
            && cache
                .banner_expires_at
                .is_some_and(|exp| std::time::Instant::now() >= exp)
        {
            s.set_banner_message("".into());
            cache.banner_expires_at = None;
        }
    }

    cache.latest_setup = Some(snap.clone());
}

fn set_settings_banner(
    weak_settings: &slint::Weak<SettingsWindow>,
    cache: &Arc<Mutex<UiCache>>,
    msg: String,
    is_error: bool,
) {
    let weak_s = weak_settings.clone();
    let cache_ref = Arc::clone(cache);
    let _ = slint::invoke_from_event_loop(move || {
        if let Ok(mut guard) = cache_ref.lock() {
            guard.banner_expires_at = if is_error || msg.is_empty() {
                None
            } else {
                Some(std::time::Instant::now() + std::time::Duration::from_secs(4))
            };
        }
        if let Some(s) = weak_s.upgrade() {
            s.set_banner_message(msg.into());
            s.set_banner_is_error(is_error);
        }
    });
}

async fn send_ipc_command(
    cmd: UiCommand,
    weak_settings: &slint::Weak<SettingsWindow>,
    weak_overlay: &slint::Weak<UnifiedOverlay>,
    cache: &Arc<Mutex<UiCache>>,
) {
    match cmd {
        UiCommand::RefreshSetupState => {
            let Ok(mut client) = IpcClient::connect(DEFAULT_IPC_ENDPOINT).await else {
                let weak_s = weak_settings.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(s) = weak_s.upgrade() {
                        s.set_status_text("Daemon starting / reconnecting...".into());
                    }
                });
                return;
            };
            if let Ok(IpcResponse::SetupState(snap)) =
                client.request(&IpcRequest::GetSetupState).await
            {
                let weak_s = weak_settings.clone();
                let cache_ref = Arc::clone(cache);
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(s) = weak_s.upgrade() else { return };
                    let mut guard = cache_ref.lock().expect("ui cache mutex");
                    apply_setup_snapshot(&s, &snap, &mut guard);
                });
            }
        }
        UiCommand::SetClipboardEnabled(enabled) => {
            if let Ok(mut client) = IpcClient::connect(DEFAULT_IPC_ENDPOINT).await
                && let Ok(IpcResponse::Config(cfg)) = client
                    .request(&IpcRequest::SetClipboardEnabled { enabled })
                    .await
            {
                let weak_s = weak_settings.clone();
                let cache_ref = Arc::clone(cache);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Ok(mut guard) = cache_ref.lock() {
                        guard.banner_expires_at =
                            Some(std::time::Instant::now() + std::time::Duration::from_secs(4));
                    }
                    if let Some(s) = weak_s.upgrade() {
                        s.set_clipboard_enabled(cfg.clipboard_enabled);
                        s.set_banner_is_error(false);
                        s.set_banner_message(
                            if cfg.clipboard_enabled {
                                "Clipboard synchronization enabled."
                            } else {
                                "Clipboard synchronization paused."
                            }
                            .into(),
                        );
                    }
                });
            }
        }
        UiCommand::SetUnifiedAltTab(enabled) => {
            if let Ok(mut client) = IpcClient::connect(DEFAULT_IPC_ENDPOINT).await
                && let Ok(IpcResponse::Config(cfg)) = client
                    .request(&IpcRequest::SetUnifiedAltTab { enabled })
                    .await
            {
                let weak_s = weak_settings.clone();
                let cache_ref = Arc::clone(cache);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Ok(mut guard) = cache_ref.lock() {
                        guard.banner_expires_at =
                            Some(std::time::Instant::now() + std::time::Duration::from_secs(4));
                    }
                    if let Some(s) = weak_s.upgrade() {
                        s.set_unified_alt_tab(cfg.unified_alt_tab);
                        s.set_banner_is_error(false);
                        s.set_banner_message(
                            if cfg.unified_alt_tab {
                                "Enabled Unified Cross-PC Alt+Tab switcher."
                            } else {
                                "Kept native Windows Alt+Tab switcher."
                            }
                            .into(),
                        );
                    }
                });
            }
        }
        UiCommand::ConnectPeer(endpoint) => match IpcClient::connect(DEFAULT_IPC_ENDPOINT).await {
            Ok(mut client) => match client.request(&IpcRequest::ConnectPeer { endpoint }).await {
                Ok(IpcResponse::Ok { message }) => {
                    set_settings_banner(weak_settings, cache, message, false);
                }
                Ok(IpcResponse::Error(err)) => {
                    set_settings_banner(weak_settings, cache, err, true);
                }
                Ok(other) => set_settings_banner(weak_settings, cache, format!("{other:?}"), false),
                Err(e) => {
                    set_settings_banner(weak_settings, cache, format!("IPC error: {e}"), true)
                }
            },
            Err(e) => {
                set_settings_banner(weak_settings, cache, format!("Daemon offline: {e}"), true);
            }
        },
        UiCommand::DisconnectPeer => {
            if let Ok(mut client) = IpcClient::connect(DEFAULT_IPC_ENDPOINT).await {
                match client.request(&IpcRequest::DisconnectPeer).await {
                    Ok(IpcResponse::Ok { message }) => {
                        set_settings_banner(weak_settings, cache, message, false);
                    }
                    Ok(IpcResponse::Error(err)) => {
                        set_settings_banner(weak_settings, cache, err, true);
                    }
                    _ => {}
                }
            }
        }
        UiCommand::RespondPairing { peer_id, approve } => {
            if let Ok(mut client) = IpcClient::connect(DEFAULT_IPC_ENDPOINT).await {
                match client
                    .request(&IpcRequest::RespondPairing { peer_id, approve })
                    .await
                {
                    Ok(IpcResponse::Ok { message }) => {
                        set_settings_banner(weak_settings, cache, message, !approve);
                    }
                    Ok(IpcResponse::Error(err)) => {
                        set_settings_banner(weak_settings, cache, err, true);
                    }
                    _ => {}
                }
            }
        }
        UiCommand::UnpairPeer(prefix) => {
            let full_id = {
                let guard = cache.lock().expect("ui cache mutex");
                guard.latest_setup.as_ref().and_then(|snap| {
                    snap.paired_peers
                        .iter()
                        .find(|p| {
                            p.peer_id.short_hex() == prefix || p.peer_id.to_string() == prefix
                        })
                        .map(|p| p.peer_id)
                })
            };
            let Some(peer_id) = full_id else {
                set_settings_banner(
                    weak_settings,
                    cache,
                    format!("Peer '{prefix}' not found."),
                    true,
                );
                return;
            };
            if let Ok(mut client) = IpcClient::connect(DEFAULT_IPC_ENDPOINT).await {
                match client.request(&IpcRequest::UnpairPeer { peer_id }).await {
                    Ok(IpcResponse::Ok { message }) => {
                        set_settings_banner(weak_settings, cache, message, false);
                    }
                    Ok(IpcResponse::Error(err)) => {
                        set_settings_banner(weak_settings, cache, err, true);
                    }
                    _ => {}
                }
            }
        }
        UiCommand::SetQuickEdge(edge) => {
            let link_params = {
                let guard = cache.lock().expect("ui cache mutex");
                guard.latest_setup.as_ref().and_then(|snap| {
                    let local_mon = snap
                        .monitors
                        .iter()
                        .find(|m| m.peer_id == snap.local_peer_id)?;
                    let target_peer = snap
                        .connected_peer
                        .as_ref()
                        .map(|p| p.peer_id)
                        .or_else(|| snap.paired_peers.first().map(|p| p.peer_id))?;
                    let target_mon = snap
                        .monitors
                        .iter()
                        .find(|m| m.peer_id == target_peer)
                        .map(|m| m.monitor.id.clone())
                        .unwrap_or_else(|| local_mon.monitor.id.clone());
                    Some((
                        snap.local_peer_id,
                        local_mon.monitor.id.clone(),
                        target_peer,
                        target_mon,
                    ))
                })
            };
            let Some((source_peer, source_monitor_id, target_peer, target_monitor_id)) =
                link_params
            else {
                set_settings_banner(
                    weak_settings,
                    cache,
                    "Connect to a peer PC first to link a screen edge.".into(),
                    true,
                );
                return;
            };

            if let Ok(mut client) = IpcClient::connect(DEFAULT_IPC_ENDPOINT).await {
                match client
                    .request(&IpcRequest::SetMonitorLink {
                        source_peer,
                        source_monitor_id,
                        source_edge: edge,
                        target_peer,
                        target_monitor_id: target_monitor_id.clone(),
                    })
                    .await
                {
                    Ok(IpcResponse::Ok { .. }) => {
                        set_settings_banner(
                            weak_settings,
                            cache,
                            format!(
                                "Linked {} edge of This PC -> {target_monitor_id}",
                                edge_label(edge)
                            ),
                            false,
                        );
                    }
                    Ok(IpcResponse::Error(err)) => {
                        set_settings_banner(weak_settings, cache, err, true);
                    }
                    _ => {}
                }
            }
        }
        UiCommand::FocusWindow { peer_id, window_id } => {
            if let Ok(mut client) = IpcClient::connect(DEFAULT_IPC_ENDPOINT).await {
                let _ = client
                    .request(&IpcRequest::FocusWindow { peer_id, window_id })
                    .await;
            }
        }
        UiCommand::FetchOverlayWindows => {
            if let Ok(mut client) = IpcClient::connect(DEFAULT_IPC_ENDPOINT).await
                && let Ok(IpcResponse::Windows(windows)) = client
                    .request(&IpcRequest::ListWindows {
                        filter: String::new(),
                    })
                    .await
            {
                let cache_ref = Arc::clone(cache);
                let weak_o = weak_overlay.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak_o.upgrade() else { return };
                    let mut guard = cache_ref.lock().expect("ui cache mutex");
                    guard.query.clear();
                    guard.selected_index = usize::from(windows.len() >= 2);
                    guard.entries = windows.iter().map(OverlayWindowItem::from).collect();
                    let visible = apply_ui_snapshot(&ui, &mut guard);
                    let height = compute_overlay_height(visible, !guard.query.is_empty());
                    #[cfg(target_os = "windows")]
                    if let Some(hwnd) = win32_overlay::extract_hwnd(ui.window()) {
                        let ms = win32_overlay::show_overlay_on_active_monitor(hwnd, 820, height);
                        ui.set_latency_text(format!("{ms:.2} ms").into());
                        return;
                    }
                    ui.window()
                        .set_size(slint::LogicalSize::new(820.0, height as f32));
                    let _ = ui.show();
                });
            }
        }
    }
}

fn hide_overlay_window(ui: &UnifiedOverlay) {
    #[cfg(target_os = "windows")]
    if let Some(hwnd) = win32_overlay::extract_hwnd(ui.window()) {
        win32_overlay::hide_overlay(hwnd);
        return;
    }
    let _ = ui.hide();
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        #[cfg(target_os = "windows")]
        win32_overlay::attach_parent_console_if_present();
        println!("yestkvm-ui {VERSION}");
        return;
    }
    if args.iter().any(|a| a == "--check") {
        #[cfg(target_os = "windows")]
        win32_overlay::attach_parent_console_if_present();
        verify_headless_self_check();
        return;
    }
    let start_minimized = args.iter().any(|a| a == "--tray" || a == "--minimized");

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    #[cfg(target_os = "windows")]
    win32_overlay::enable_per_monitor_dpi_awareness();

    // Pre-warm hidden overlay window off-screen so Alt+Tab popups render in <16 ms with zero flash.
    let overlay = UnifiedOverlay::new().expect("initialize Slint UnifiedOverlay window");
    overlay
        .window()
        .set_position(slint::PhysicalPosition::new(-32000, -32000));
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

    let settings = SettingsWindow::new().expect("initialize Slint SettingsWindow");
    settings.window().on_close_requested({
        let weak_s = settings.as_weak();
        move || {
            if let Some(s) = weak_s.upgrade() {
                let _ = s.hide();
            }
            CloseRequestResponse::HideWindow
        }
    });
    if !start_minimized {
        let _ = settings.show();
    }
    #[cfg(target_os = "windows")]
    if let Some(hwnd) = win32_overlay::extract_hwnd(settings.window()) {
        win32_overlay::apply_dark_titlebar(hwnd);
    }

    let tray_handle = match tray::TrayHandle::create() {
        Ok(handle) => Some(handle),
        Err(err) => {
            tracing::warn!(%err, "system tray icon unavailable in current desktop session");
            None
        }
    };

    let daemon_child: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
    let cache = Arc::new(Mutex::new(UiCache::default()));
    let weak_ui = overlay.as_weak();
    let weak_settings = settings.as_weak();
    let cache_bg = Arc::clone(&cache);
    let (cmd_tx, cmd_rx) = flume::unbounded::<UiCommand>();

    let cmd_thread_settings = weak_settings.clone();
    let cmd_thread_overlay = weak_ui.clone();
    let cmd_thread_cache = Arc::clone(&cache);
    let daemon_child_bg = Arc::clone(&daemon_child);
    let initial_cmd_tx = cmd_tx.clone();
    std::thread::Builder::new()
        .name("yestkvm-ui-cmd".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build UI command runtime");
            rt.block_on(async move {
                if let Err(msg) = ensure_daemon_running(&daemon_child_bg).await {
                    set_settings_banner(&cmd_thread_settings, &cmd_thread_cache, msg, false);
                }
                let _ = initial_cmd_tx.send(UiCommand::RefreshSetupState);
                while let Ok(cmd) = cmd_rx.recv_async().await {
                    send_ipc_command(
                        cmd,
                        &cmd_thread_settings,
                        &cmd_thread_overlay,
                        &cmd_thread_cache,
                    )
                    .await;
                }
            });
        })
        .expect("spawn UI command thread");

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
                                            let visible = apply_ui_snapshot(&ui, &mut guard);
                                            let height = compute_overlay_height(
                                                visible,
                                                !guard.query.is_empty(),
                                            );
                                            #[cfg(target_os = "windows")]
                                            if let Some(hwnd) =
                                                win32_overlay::extract_hwnd(ui.window())
                                            {
                                                let ms =
                                                    win32_overlay::show_overlay_on_active_monitor(
                                                        hwnd, 820, height,
                                                    );
                                                ui.set_latency_text(format!("{ms:.2} ms").into());
                                            }
                                            #[cfg(not(target_os = "windows"))]
                                            {
                                                ui.window().set_size(slint::LogicalSize::new(
                                                    820.0,
                                                    height as f32,
                                                ));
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
                                            let _ = apply_ui_snapshot(&ui, &mut guard);
                                        }
                                        OverlayIpcEvent::IconLoaded {
                                            hash,
                                            width,
                                            height,
                                            rgba,
                                        } => {
                                            guard.icons.insert(hash, (width, height, rgba));
                                            if !guard.entries.is_empty() {
                                                let _ = apply_ui_snapshot(&ui, &mut guard);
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
                hide_overlay_window(&ui);
            }
        }
    });

    overlay.on_item_activated({
        let weak = overlay.as_weak();
        let cache_ref = Arc::clone(&cache);
        let tx = cmd_tx.clone();
        move |idx| {
            let selected = if idx >= 0 {
                let guard = cache_ref.lock().expect("ui cache mutex");
                let abs_idx = guard.window_start + (idx as usize);
                guard.entries.get(abs_idx).cloned()
            } else {
                None
            };
            if let Some(item) = selected {
                let _ = tx.send(UiCommand::FocusWindow {
                    peer_id: item.peer_id,
                    window_id: item.window_id,
                });
            }
            if let Some(ui) = weak.upgrade() {
                hide_overlay_window(&ui);
            }
        }
    });

    settings.on_refresh_requested({
        let tx = cmd_tx.clone();
        move || {
            let _ = tx.send(UiCommand::RefreshSetupState);
        }
    });

    settings.on_toggle_clipboard({
        let tx = cmd_tx.clone();
        move |enabled| {
            let _ = tx.send(UiCommand::SetClipboardEnabled(enabled));
        }
    });

    settings.on_toggle_unified_alt_tab({
        let tx = cmd_tx.clone();
        move |enabled| {
            let _ = tx.send(UiCommand::SetUnifiedAltTab(enabled));
            let _ = tx.send(UiCommand::RefreshSetupState);
        }
    });

    settings.on_connect_peer({
        let tx = cmd_tx.clone();
        move |endpoint| {
            let _ = tx.send(UiCommand::ConnectPeer(endpoint.to_string()));
            let _ = tx.send(UiCommand::RefreshSetupState);
        }
    });

    settings.on_disconnect_peer({
        let tx = cmd_tx.clone();
        move || {
            let _ = tx.send(UiCommand::DisconnectPeer);
            let _ = tx.send(UiCommand::RefreshSetupState);
        }
    });

    settings.on_approve_pairing({
        let tx = cmd_tx.clone();
        let cache_ref = Arc::clone(&cache);
        move |approve| {
            let peer_id = cache_ref
                .lock()
                .expect("ui cache mutex")
                .latest_setup
                .as_ref()
                .and_then(|s| s.pending_pairing.as_ref().map(|p| p.peer_id));
            if let Some(peer_id) = peer_id {
                let _ = tx.send(UiCommand::RespondPairing { peer_id, approve });
                let _ = tx.send(UiCommand::RefreshSetupState);
            }
        }
    });

    settings.on_unpair_peer({
        let tx = cmd_tx.clone();
        move |peer_hex| {
            let _ = tx.send(UiCommand::UnpairPeer(peer_hex.to_string()));
            let _ = tx.send(UiCommand::RefreshSetupState);
        }
    });

    settings.on_set_quick_edge({
        let tx = cmd_tx.clone();
        move |edge_name| {
            if let Some(edge) = parse_quick_edge(&edge_name) {
                let _ = tx.send(UiCommand::SetQuickEdge(edge));
                let _ = tx.send(UiCommand::RefreshSetupState);
            }
        }
    });

    settings.on_copy_local_address({
        let weak_s = settings.as_weak();
        let cache_ref = Arc::clone(&cache);
        move || {
            let addr = {
                let guard = cache_ref.lock().expect("ui cache mutex");
                guard.latest_setup.as_ref().map(|s| {
                    let ip = s
                        .local_addresses
                        .first()
                        .map(String::as_str)
                        .unwrap_or("127.0.0.1");
                    format!("{ip}:{}", s.listen_port)
                })
            };
            let Some(addr) = addr else {
                return;
            };
            #[cfg(target_os = "windows")]
            let copy_res = win32_overlay::copy_text_to_clipboard(&addr);
            #[cfg(not(target_os = "windows"))]
            let copy_res: Result<(), String> = Err(format!("Copy IP {addr} unsupported"));

            match copy_res {
                Ok(()) => {
                    set_settings_banner(
                        &weak_s,
                        &cache_ref,
                        format!("Copied {addr} to clipboard"),
                        false,
                    );
                }
                Err(err) => {
                    set_settings_banner(&weak_s, &cache_ref, err, true);
                }
            }
        }
    });

    settings.on_open_network_settings({
        let weak_s = settings.as_weak();
        move || {
            open_system_network_settings();
            if let Some(s) = weak_s.upgrade() {
                s.set_banner_is_error(false);
                s.set_banner_message(
                    "Opened Windows Network Settings — set profile to Private for LAN pairing."
                        .into(),
                );
            }
        }
    });

    settings.on_open_overlay_requested({
        let tx = cmd_tx.clone();
        move || {
            let _ = tx.send(UiCommand::FetchOverlayWindows);
        }
    });

    let poll_timer = slint::Timer::default();
    poll_timer.start(
        slint::TimerMode::Repeated,
        std::time::Duration::from_secs(1),
        {
            let tx = cmd_tx.clone();
            move || {
                let _ = tx.send(UiCommand::RefreshSetupState);
            }
        },
    );

    let tray_timer = slint::Timer::default();
    tray_timer.start(
        slint::TimerMode::Repeated,
        std::time::Duration::from_millis(100),
        {
            let weak_s = settings.as_weak();
            let tx = cmd_tx.clone();
            move || {
                let Some(handle) = &tray_handle else {
                    return;
                };
                while let Some(action) = handle.poll_action() {
                    match action {
                        TrayAction::OpenSettings => {
                            let _ = tx.send(UiCommand::RefreshSetupState);
                            if let Some(s) = weak_s.upgrade() {
                                let _ = s.show();
                            }
                        }
                        TrayAction::ShowOverlay => {
                            let _ = tx.send(UiCommand::FetchOverlayWindows);
                        }
                        TrayAction::ToggleClipboard => {
                            if let Some(s) = weak_s.upgrade() {
                                let next = !s.get_clipboard_enabled();
                                let _ = tx.send(UiCommand::SetClipboardEnabled(next));
                            }
                        }
                        TrayAction::Quit => {
                            let _ = slint::quit_event_loop();
                        }
                    }
                }
            }
        },
    );

    slint::run_event_loop_until_quit().expect("run Slint event loop");
    drop(tray_timer);
    drop(poll_timer);
    if let Ok(mut guard) = daemon_child.lock()
        && let Some(mut child) = guard.take()
    {
        let _ = child.kill();
        let _ = child.wait();
    }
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
        let entry = item_to_window_entry(&item, &icons, Some(PeerId::from_bytes([1u8; 32])));
        assert!(entry.has_icon);
        assert!(entry.is_local);
        assert_eq!(entry.initial, "C");
        assert_eq!(entry.icon.size().width, 2);
        assert_eq!(entry.icon.size().height, 2);
    }

    #[test]
    fn overlay_window_slicing_and_height_scale_bounded() {
        let items: Vec<OverlayWindowItem> = (0..12)
            .map(|i| OverlayWindowItem {
                peer_id: PeerId::from_bytes([1u8; 32]),
                peer_name: "PC-1".into(),
                window_id: WindowId(i as u64),
                app_name: format!("App{i}"),
                title: format!("Title {i}"),
                icon_hash: None,
                is_elevated: false,
            })
            .collect();
        let (start, slice, rel) = slice_overlay_window(&items, 0, OVERLAY_MAX_VISIBLE);
        assert_eq!((start, slice.len(), rel), (0, 8, 0));

        let (start_mid, slice_mid, rel_mid) = slice_overlay_window(&items, 9, OVERLAY_MAX_VISIBLE);
        assert_eq!(slice_mid.len(), 8);
        assert_eq!(slice_mid[rel_mid].window_id, WindowId(9));
        assert_eq!(start_mid + rel_mid, 9);

        assert_eq!(compute_overlay_height(3, false), 206);
        assert_eq!(compute_overlay_height(5, false), 344);
        assert_eq!(compute_overlay_height(8, true), 390);
        assert_eq!(app_initial("  vs code"), "V");
        assert_eq!(app_initial("---"), "W");
    }

    #[test]
    fn parse_quick_edge_maps_cardinals_case_insensitively() {
        assert_eq!(parse_quick_edge("Left"), Some(ScreenEdge::Left));
        assert_eq!(parse_quick_edge("RIGHT"), Some(ScreenEdge::Right));
        assert_eq!(parse_quick_edge(" top "), Some(ScreenEdge::Top));
        assert_eq!(parse_quick_edge("bottom"), Some(ScreenEdge::Bottom));
        assert_eq!(parse_quick_edge("diagonal"), None);
    }

    #[test]
    fn format_local_address_badge_includes_name_ips_and_port() {
        let formatted = format_local_address_badge("DESKTOP-A", &["192.168.1.42".into()], 24800);
        assert_eq!(formatted, "DESKTOP-A • 192.168.1.42:24800");
        let fallback = format_local_address_badge("LAPTOP", &[], 24800);
        assert_eq!(fallback, "LAPTOP • 127.0.0.1:24800");
    }
}
