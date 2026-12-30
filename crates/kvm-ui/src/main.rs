#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

slint::include_modules!();

mod elevation;
mod prefs;
mod running;
mod startup;
mod tray;
mod updates;
#[cfg(target_os = "windows")]
mod win32_overlay;

use kvm_core::{Hotkey, PeerId, PeerProblem, ScreenEdge, WindowId, WindowInfo};
use kvm_ipc::{
    Check, ConnectedPeer, DEFAULT_IPC_ENDPOINT, DiscoveredPeerItem, IpcClient, IpcRequest,
    IpcResponse, OverlayIpcEvent, OverlayWindowItem, PeerMonitorItem, PeerSummary,
    SetupStateSnapshot, Sharing,
};
use raw_window_handle::HasWindowHandle;
use running::Running;
use slint::{
    CloseRequestResponse, ComponentHandle, Image, ModelRc, Rgba8Pixel, SharedPixelBuffer,
    SharedString, VecModel,
};
use std::collections::HashMap;
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tray::{TrayAction, TrayStatus};

const VERSION: &str = env!("CARGO_PKG_VERSION");

enum UiCommand {
    RefreshSetupState,
    ProbeLatency,
    PanicReclaim,
    SetClipboardEnabled(bool),
    SetUnifiedAltTab(bool),
    /// Name and value for `Options::set`.
    SetOption(String, String),
    SetMouseScale {
        dpi_scaling_enabled: bool,
        sensitivity_pct: u16,
    },
    SetCursorLocked(bool),
    SetDirectP2p(bool),
    ScanDirectLink,
    SetWindowStreaming {
        enabled: bool,
        drag_to_stream: bool,
        quality_preset: String,
    },
    StartWindowStream(WindowId),
    OpenPeerWindow(WindowId),
    StartDisplayStream(String),
    RefreshDisplayOutputs,
    /// Installs (or removes) the driver with this name, see [`kvm_cli::DRIVER_NAMES`].
    ChangeDriver(String, bool),
    ExtendVdd,
    DetachVdd,
    StopWindowStream(Option<u64>),
    ConnectPeer(String),
    /// Short id of the PC.
    DisconnectPeer(String),
    RespondPairing {
        peer_id: PeerId,
        approve: bool,
    },
    UnpairPeer(String),
    /// Short id of the PC.
    WakePeer(String),
    /// Edge for a connected PC, given by its short id.
    SetQuickEdge(String, ScreenEdge),
    FocusWindow {
        peer_id: PeerId,
        window_id: WindowId,
    },
    FetchOverlayWindows,
    FetchImages(Vec<[u8; 32]>),
}

struct UiCache {
    entries: Vec<OverlayWindowItem>,
    query: String,
    selected_index: usize,
    window_start: usize,
    icons: HashMap<[u8; 32], (u32, u32, Vec<u8>)>,
    local_peer_id: Option<PeerId>,
    latest_setup: Option<SetupStateSnapshot>,
    last_discovered: Vec<DiscoveredPeerItem>,
    last_paired: Vec<PeerSummary>,
    last_connected: Vec<ConnectedPeer>,
    last_sharing: Option<(Sharing, Sharing)>,
    last_monitors: Vec<PeerMonitorItem>,
    has_rendered_lists: bool,
    last_pairing_code: Option<String>,
    last_error_seen: Option<String>,
    banner_expires_at: Option<std::time::Instant>,
    last_synced_sensitivity_pct: Option<u16>,
    last_synced_hotkeys: Option<(Option<Hotkey>, Option<Hotkey>)>,
    device_filter: String,
    event_log: Vec<String>,
    last_logged_status: Option<String>,
    last_logged_profile: Option<String>,
    desired_tray: (TrayStatus, String),
    desired_checks: (bool, bool, bool, bool),
    desired_p2p: (bool, bool),
    drivers: Vec<DriverRow>,
    drivers_shown: Vec<DriverRow>,
    drivers_checked: Option<std::time::Instant>,
    /// The one that is being installed or removed.
    changing_driver: Option<String>,
}

impl Default for UiCache {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            query: String::new(),
            selected_index: 0,
            window_start: 0,
            icons: HashMap::new(),
            local_peer_id: None,
            latest_setup: None,
            last_discovered: Vec::new(),
            last_paired: Vec::new(),
            last_connected: Vec::new(),
            last_sharing: None,
            last_monitors: Vec::new(),
            has_rendered_lists: false,
            last_pairing_code: None,
            last_error_seen: None,
            banner_expires_at: None,
            last_synced_sensitivity_pct: None,
            last_synced_hotkeys: None,
            device_filter: String::new(),
            event_log: Vec::new(),
            last_logged_status: None,
            last_logged_profile: None,
            desired_tray: (
                TrayStatus::Standby,
                "Yest KVM (Standby, click to show)".into(),
            ),
            desired_checks: (false, true, false, false),
            desired_p2p: (false, false),
            drivers: Vec::new(),
            drivers_shown: Vec::new(),
            drivers_checked: None,
            changing_driver: None,
        }
    }
}

fn push_diag_log(cache: &mut UiCache, uptime_secs: u64, line: String) {
    if cache
        .event_log
        .first()
        .is_some_and(|prev| prev.ends_with(&line))
    {
        return;
    }
    let formatted = format!("[{:02}:{:02}] {line}", uptime_secs / 60, uptime_secs % 60);
    cache.event_log.insert(0, formatted);
    cache.event_log.truncate(12);
}

fn validate_connect_endpoint(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Enter an IP address or IP:port, like 192.168.0.137.".into());
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err("Address cannot have spaces.".into());
    }
    Ok(trimmed.to_string())
}

const OVERLAY_WIDTH_PX: i32 = 920;

fn app_initial(app_name: &str) -> String {
    app_name
        .trim()
        .chars()
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_ascii_uppercase().to_string())
        .unwrap_or_else(|| "W".into())
}

/// Most windows the switcher lists, so a long list stays quick to build.
const OVERLAY_MAX_ENTRIES: usize = 64;
const OVERLAY_GAP: i32 = 10;
/// Rows on screen before the switcher scrolls.
const OVERLAY_ROWS_SHOWN: usize = 3;

/// Card size and grid of the switcher. Up to 8 windows get large cards, more get smaller ones,
/// and past 15 the cards keep their size and the list scrolls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OverlayGrid {
    columns: usize,
    card_w: i32,
    card_h: i32,
    rows: usize,
    visible_rows: usize,
}

fn overlay_grid(count: usize) -> OverlayGrid {
    let (columns, card_w, card_h) = if count <= 8 {
        (4, 214, 162)
    } else {
        (5, 166, 130)
    };
    let rows = count.div_ceil(columns).max(1);
    OverlayGrid {
        columns,
        card_w,
        card_h,
        rows,
        visible_rows: rows.min(OVERLAY_ROWS_SHOWN),
    }
}

fn compute_overlay_height(count: usize, has_query: bool) -> i32 {
    let grid = overlay_grid(count);
    let query_band = if has_query { 46 } else { 0 };
    68 + query_band + grid.visible_rows as i32 * (grid.card_h + OVERLAY_GAP)
}

/// First row on screen after the selection moved: scrolls only as far as needed to show it.
fn overlay_top_row(selected: usize, grid: &OverlayGrid, top: usize) -> usize {
    let row = selected / grid.columns;
    let top = if row < top {
        row
    } else if row >= top + grid.visible_rows {
        row + 1 - grid.visible_rows
    } else {
        top
    };
    top.min(grid.rows - grid.visible_rows)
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

fn parse_mouse_sensitivity_input(raw: &str) -> Option<u16> {
    let trimmed = raw.trim();
    let numeric = trimmed.strip_suffix('%').unwrap_or(trimmed).trim();
    if numeric.is_empty() || !numeric.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let parsed = numeric.parse::<u16>().ok()?;
    if parsed == 0 {
        return None;
    }
    Some(parsed.clamp(25, 400))
}

fn matches_device_filter(needle: &str, fields: &[&str]) -> bool {
    let q = needle.trim().to_ascii_lowercase();
    if q.is_empty() {
        return true;
    }
    fields.iter().any(|f| f.to_ascii_lowercase().contains(&q))
}

fn render_filtered_peer_lists(
    s: &SettingsWindow,
    discovered_src: &[DiscoveredPeerItem],
    paired_src: &[PeerSummary],
    filter: &str,
) {
    let discovered: Vec<DiscoveredPeerRow> = discovered_src
        .iter()
        .filter(|d| {
            let connected = |p: &PeerSummary| p.connected && p.peer_id == d.peer_id;
            !paired_src.iter().any(connected)
                && matches_device_filter(filter, &[&d.display_name, &d.endpoint])
        })
        .map(|d| DiscoveredPeerRow {
            name: d.display_name.as_str().into(),
            endpoint: d.endpoint.as_str().into(),
        })
        .collect();
    s.set_discovered_peers(ModelRc::from(Rc::new(VecModel::from(discovered))));

    let sleeping: Vec<SleepingPeerRow> = paired_src
        .iter()
        .filter(|p| !p.connected && !discovered_src.iter().any(|d| d.peer_id == p.peer_id))
        .filter(|p| matches_device_filter(filter, &[&p.display_name]))
        .filter_map(|p| {
            Some(SleepingPeerRow {
                name: p.display_name.as_str().into(),
                peer_hex: p.peer_id.short_hex().into(),
                detail: wake_detail(p.can_wake?).into(),
            })
        })
        .collect();
    s.set_sleeping_peers(ModelRc::from(Rc::new(VecModel::from(sleeping))));

    let paired: Vec<PairedPeerRow> = paired_src
        .iter()
        .filter(|p| {
            let short = p.peer_id.short_hex();
            matches_device_filter(filter, &[&p.display_name, &short])
        })
        .map(|p| PairedPeerRow {
            name: p.display_name.as_str().into(),
            peer_hex: p.peer_id.short_hex().into(),
            connected: p.connected,
        })
        .collect();
    s.set_paired_peers(ModelRc::from(Rc::new(VecModel::from(paired))));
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

fn wake_detail(ready: bool) -> &'static str {
    if ready {
        "Not connected. Asleep, off, or Yest KVM is not running"
    } else {
        "Not connected. Its network adapter was not set to wake it, or had no cable"
    }
}

fn problem_label(problem: PeerProblem) -> &'static str {
    match problem {
        PeerProblem::Blocked => "Locked or asking for an administrator. Use its own keyboard.",
        PeerProblem::Silent => "No answer. The mouse stays here until it is back.",
    }
}

/// How the installer opens Yest KVM after an update.
const UPDATED_ARG: &str = "--updated";

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LaunchMode {
    Version,
    Check,
    Daemon(Vec<String>),
    Cli(Vec<String>),
    Gui { start_minimized: bool },
}

pub(crate) fn classify_launch_mode(args: &[String]) -> LaunchMode {
    if args.is_empty() {
        return LaunchMode::Gui {
            start_minimized: false,
        };
    }
    if args.iter().any(|a| a == "--daemon") {
        let forwarded: Vec<String> = args
            .iter()
            .filter(|a| a.as_str() != "--daemon")
            .cloned()
            .collect();
        return LaunchMode::Daemon(forwarded);
    }
    if args.iter().any(|a| a == "--version" || a == "-V") && !kvm_cli::is_cli_subcommand(&args[0]) {
        return LaunchMode::Version;
    }
    if args.iter().any(|a| a == "--check") {
        return LaunchMode::Check;
    }
    if args.iter().all(|a| {
        matches!(
            a.as_str(),
            "--tray" | "--minimized" | "--settings" | UPDATED_ARG
        )
    }) {
        let start_minimized = args.iter().any(|a| a == "--tray" || a == "--minimized")
            && !args.iter().any(|a| a == "--settings");
        return LaunchMode::Gui { start_minimized };
    }
    LaunchMode::Cli(args.to_vec())
}

/// Checks if a local `yestkvm` instance is already listening on the IPC endpoint.
///
/// When `wake_ui` is true, sends [`IpcRequest::ShowMainWindow`] so an already-running
/// tray instance brings its Control Center to the front (`"shown"`), or detects a
/// headless `--daemon` instance (`"headless"`) so the GUI can attach to it cleanly.
fn try_activate_existing_instance(wake_ui: bool) -> Option<String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    rt.block_on(async {
        let mut client = tokio::time::timeout(
            Duration::from_millis(150),
            IpcClient::connect(DEFAULT_IPC_ENDPOINT),
        )
        .await
        .ok()?
        .ok()?;
        let req = if wake_ui {
            IpcRequest::ShowMainWindow
        } else {
            IpcRequest::Ping
        };
        match tokio::time::timeout(Duration::from_millis(400), client.request(&req)).await {
            Ok(Ok(IpcResponse::Ok { message })) => Some(message),
            Ok(Ok(IpcResponse::Pong { .. })) => Some("attached".into()),
            _ => None,
        }
    })
}

async fn wait_for_ipc_ready() -> Result<(), String> {
    for _ in 0..40 {
        if tokio::time::timeout(
            Duration::from_millis(120),
            IpcClient::connect(DEFAULT_IPC_ENDPOINT),
        )
        .await
        .is_ok_and(|res| res.is_ok())
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err("Starting background KVM engine...".into())
}

struct IsolatedDaemonGuard {
    child: Option<Child>,
    #[cfg(target_os = "windows")]
    _job: Option<win32_overlay::ChildJobGuard>,
}

impl IsolatedDaemonGuard {
    fn stop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            rt.block_on(async {
                if let Ok(Ok(mut client)) = tokio::time::timeout(
                    Duration::from_millis(150),
                    IpcClient::connect(DEFAULT_IPC_ENDPOINT),
                )
                .await
                {
                    let _ = tokio::time::timeout(
                        Duration::from_millis(250),
                        client.request(&IpcRequest::Shutdown),
                    )
                    .await;
                }
            });
        }
        // Quitting may still be moving windows off the virtual monitor and detaching it.
        for _ in 0..400 {
            if let Ok(Some(_)) = child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for IsolatedDaemonGuard {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Spawns `yestkvm.exe --daemon --parent-pid <pid>` in a separate OS process so the
/// Win32 `WH_KEYBOARD_LL` + mouse Raw Input hooks are completely isolated from Slint/`winit`
/// message loops while distributing only one portable `.exe`.
fn spawn_isolated_daemon_child() -> Result<IsolatedDaemonGuard, String> {
    let exe = std::env::current_exe().map_err(|e| format!("resolve current exe path: {e}"))?;
    let mut cmd = Command::new(&exe);
    cmd.args(["--daemon", "--parent-pid", &std::process::id().to_string()])
        .stdin(Stdio::null())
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
        .map_err(|e| format!("spawn isolated daemon {}: {e}", exe.display()))?;
    #[cfg(target_os = "windows")]
    let job = win32_overlay::create_kill_on_close_job(&child);
    Ok(IsolatedDaemonGuard {
        child: Some(child),
        #[cfg(target_os = "windows")]
        _job: job,
    })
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

/// Opens a web page. Going through Explorer keeps the browser from running as administrator when
/// Yest KVM does.
fn open_page(page: &str) {
    #[cfg(windows)]
    let program = "explorer.exe";
    #[cfg(not(windows))]
    let program = "open";
    if let Err(err) = Command::new(program).arg(page).spawn() {
        tracing::warn!(%err, page, "could not open the page");
    }
}

fn open_system_display_settings() {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = Command::new("cmd")
            .args(["/C", "start", "", "ms-settings:display"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
}

fn open_log_folder() {
    let Some(dir) = kvm_daemon::log_file::log_dir() else {
        return;
    };
    #[cfg(windows)]
    let program = "explorer.exe";
    #[cfg(not(windows))]
    let program = "open";
    if let Err(err) = Command::new(program).arg(&dir).spawn() {
        tracing::warn!(%err, "could not open the log folder");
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

    let maybe_preview = item
        .thumbnail_hash
        .as_ref()
        .and_then(|hash| icons.get(hash))
        .and_then(|(w, h, rgba)| rgba_to_slint_image(*w, *h, rgba));

    let (preview, has_preview) = match maybe_preview {
        Some(img) => (img, true),
        None => (Image::default(), false),
    };

    WindowEntry {
        app_name: item.app_name.as_str().into(),
        title: item.title.as_str().into(),
        peer_name: item.peer_name.as_str().into(),
        is_local: local_peer_id.is_some_and(|id| id == item.peer_id),
        initial: app_initial(&item.app_name).into(),
        streamed_from: item.streamed_from.as_deref().unwrap_or_default().into(),
        uipi_protected: item.is_elevated,
        icon,
        has_icon,
        preview,
        has_preview,
    }
}

fn collect_missing_image_hashes(entries: &[OverlayWindowItem], cache: &UiCache) -> Vec<[u8; 32]> {
    let mut missing = Vec::new();
    for item in entries.iter().take(OVERLAY_MAX_ENTRIES) {
        for hash in [item.icon_hash, item.thumbnail_hash].into_iter().flatten() {
            if !cache.icons.contains_key(&hash) && !missing.contains(&hash) {
                missing.push(hash);
            }
        }
    }
    missing
}

/// Shows a saved quality, such as `balanced` or `custom 1440p 60fps 30mbps`, in Settings.
/// The preset id and the resolution, fps and Mbps it streams at, so a preset shows what it does.
/// Height 0 means the window's own size.
fn quality_fields(saved: &str) -> (String, i32, i32, i32) {
    use kvm_stream::StreamQualityPreset;
    let quality = StreamQualityPreset::from_str_lossy(saved);
    let id = match quality {
        StreamQualityPreset::Custom { .. } => "custom".to_string(),
        preset => preset.to_string(),
    };
    (
        id,
        quality.max_height() as i32,
        i32::from(quality.max_fps()),
        (quality.bitrate_kbps() / 1000) as i32,
    )
}

fn show_stream_quality(s: &SettingsWindow, saved: &str) {
    let (id, height, fps, mbps) = quality_fields(saved);
    s.set_stream_quality_preset(id.into());
    s.set_custom_height(height);
    s.set_custom_fps(fps);
    s.set_custom_mbps(mbps);
}

fn info_to_window_entry(info: &WindowInfo) -> WindowEntry {
    item_to_window_entry(&OverlayWindowItem::from(info), &HashMap::new(), None)
}

fn apply_ui_snapshot(ui: &UnifiedOverlay, cache: &mut UiCache) -> usize {
    let local_peer_id = cache.local_peer_id;
    let shown = &cache.entries[..cache.entries.len().min(OVERLAY_MAX_ENTRIES)];
    let total = shown.len();
    let entries: Vec<WindowEntry> = shown
        .iter()
        .map(|item| item_to_window_entry(item, &cache.icons, local_peer_id))
        .collect();
    let selected = cache.selected_index.min(total.saturating_sub(1));
    cache.window_start = 0;

    let grid = overlay_grid(total);
    let row_h = grid.card_h + OVERLAY_GAP;
    let top = (-ui.get_scroll_y() / row_h as f32).round().max(0.0) as usize;
    let top = overlay_top_row(selected, &grid, top);

    let count_text = match total {
        0 => String::new(),
        1 => "1 window".into(),
        n => format!("{n} windows"),
    };
    ui.set_search_query(cache.query.as_str().into());
    ui.set_columns(grid.columns as i32);
    ui.set_card_width(grid.card_w as f32);
    ui.set_card_height(grid.card_h as f32);
    ui.set_rows(grid.rows as i32);
    ui.set_visible_rows(grid.visible_rows as i32);
    ui.set_entries(ModelRc::from(Rc::new(VecModel::from(entries))));
    ui.set_selected_index(selected as i32);
    ui.set_scroll_y(-((top as i32 * row_h) as f32));
    ui.set_count_text(count_text.into());
    total
}

fn verify_headless_self_check() {
    let info = WindowInfo {
        peer_id: kvm_core::PeerId::from_bytes([1u8; 32]),
        peer_name: "Local".into(),
        window_id: kvm_core::WindowId(1),
        app_name: "yestkvm".into(),
        title: format!("Pre-Warmed Overlay Check ({DEFAULT_IPC_ENDPOINT})"),
        icon_hash: None,
        thumbnail_hash: None,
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
    let daemon_windows =
        kvm_daemon::runtime::verify_self_check().expect("verify embedded daemon smoke check");
    println!(
        "yestkvm {VERSION} self-check ok (daemon_windows={daemon_windows}, ipc={DEFAULT_IPC_ENDPOINT})"
    );
}

fn format_us_as_ms(us: u64) -> String {
    if us == 0 {
        "-- ms".into()
    } else {
        format!("{:.2} ms", us as f64 / 1000.0)
    }
}

fn apply_setup_snapshot(
    s: &SettingsWindow,
    snap: &SetupStateSnapshot,
    cache: &mut UiCache,
    settings_visible: &AtomicBool,
) {
    cache.local_peer_id = Some(snap.local_peer_id);
    let has_peer = snap.connected_peer.is_some();
    let controlled = snap.connected_peers.iter().find(|p| p.controlled);
    let d = &snap.diagnostics;

    let rtt_text = if has_peer {
        format_us_as_ms(d.rtt_us)
    } else {
        "-- ms".into()
    };
    let tray_status = if !has_peer {
        TrayStatus::Standby
    } else if controlled.is_some() || d.input_state.starts_with("Controlled") {
        TrayStatus::Controlling
    } else {
        TrayStatus::Connected
    };
    let primary_ip = snap
        .local_addresses
        .first()
        .map(String::as_str)
        .unwrap_or("127.0.0.1");
    let tray_tooltip = match &snap.connected_peer {
        Some(_) if snap.connected_peers.len() > 1 => match controlled {
            Some(peer) => format!("Yest KVM: Controlling {}", peer.display_name),
            None => format!("Yest KVM: {} PCs connected", snap.connected_peers.len()),
        },
        Some(peer) => format!(
            "Yest KVM: {} ({}, {rtt_text})",
            d.input_state, peer.display_name
        ),
        None => format!("Yest KVM: Standby ({primary_ip}:{})", snap.listen_port),
    };
    cache.desired_tray = (tray_status, tray_tooltip);
    cache.desired_checks = (
        snap.unified_alt_tab,
        snap.clipboard_enabled,
        snap.dpi_scaling_enabled,
        snap.cursor_locked,
    );
    let can_p2p = has_peer && snap.p2p_local_supported && snap.p2p_remote_supported;
    let p2p_checked = snap.p2p_active || snap.p2p_enabled;
    cache.desired_p2p = (can_p2p, p2p_checked);

    s.set_version_text(format!("v{VERSION}").into());
    s.set_status_text(snap.connection_status.as_str().into());
    s.set_peer_name(snap.display_name.as_str().into());
    s.set_local_ip_text(primary_ip.into());
    s.set_tcp_port_text(snap.listen_port.to_string().into());
    s.set_udp_port_text(snap.udp_port.to_string().into());
    s.set_local_address_text(
        format_local_address_badge(&snap.display_name, &snap.local_addresses, snap.listen_port)
            .into(),
    );
    s.set_network_profile(snap.network_profile.as_str().into());
    s.set_ports_text(format!("TCP {} / UDP {}", snap.listen_port, snap.udp_port).into());
    s.set_clipboard_enabled(snap.clipboard_enabled);
    s.set_unified_alt_tab(snap.unified_alt_tab);
    s.set_dpi_scaling_enabled(snap.dpi_scaling_enabled);
    s.set_cursor_locked(snap.cursor_locked);
    s.set_mouse_sensitivity_pct(i32::from(snap.mouse_sensitivity_pct));
    if cache.last_synced_sensitivity_pct != Some(snap.mouse_sensitivity_pct) {
        cache.last_synced_sensitivity_pct = Some(snap.mouse_sensitivity_pct);
        s.set_sensitivity_input_text(snap.mouse_sensitivity_pct.to_string().into());
    }
    let options = &snap.options;
    s.set_clipboard_direction(options.clipboard_direction.as_str().into());
    s.set_clipboard_text(options.clipboard_text);
    s.set_clipboard_images(options.clipboard_images);
    s.set_clipboard_files(options.clipboard_files);
    s.set_peer_sound(options.play_peer_sound);
    s.set_send_microphone(options.send_microphone);
    s.set_send_gamepad(options.send_gamepad);
    s.set_connect_on_start(options.connect_on_start);
    s.set_keep_awake(options.keep_awake);
    s.set_hevc(options.hevc);
    s.set_app_size(options.get("app-size").unwrap_or_default().into());
    s.set_screen_scale((s.window().scale_factor() * 100.0).round() as i32);
    // Only after a change, so a refresh does not overwrite what is being typed.
    let hotkeys = (options.switch_hotkey, options.lock_hotkey);
    if cache.last_synced_hotkeys != Some(hotkeys) {
        cache.last_synced_hotkeys = Some(hotkeys);
        let text = |key: Option<Hotkey>| key.map(String::from).unwrap_or_default();
        s.set_switch_hotkey(text(hotkeys.0).into());
        s.set_lock_hotkey(text(hotkeys.1).into());
    }
    s.set_p2p_local_supported(snap.p2p_local_supported);
    s.set_p2p_remote_supported(snap.p2p_remote_supported);
    s.set_p2p_enabled(snap.p2p_enabled);
    s.set_p2p_active(snap.p2p_active);
    s.set_p2p_connecting(snap.p2p_connecting);
    s.set_p2p_status_text(snap.p2p_status_text.as_str().into());
    s.set_window_streaming_enabled(snap.window_streaming_enabled);
    s.set_drag_to_stream_enabled(snap.drag_to_stream_enabled);
    show_stream_quality(s, &snap.stream_quality_preset);
    s.set_stream_capability_text(snap.stream_capability_text.as_str().into());
    s.set_stream_hw_encoder(snap.stream_hw_encoder);
    s.set_vdd_installed(snap.vdd_installed);
    s.set_vdd_extended(snap.vdd_state == kvm_core::VddState::ExtendedActive);
    s.set_vdd_status_text(snap.vdd_status_text.as_str().into());
    let disp_rows: Vec<DisplayOutputRow> = snap
        .display_outputs
        .iter()
        .map(|d| {
            let name = if d.friendly_name.is_empty() {
                &d.adapter_name
            } else {
                &d.friendly_name
            };
            let role = if d.is_virtual {
                "Virtual Display"
            } else if d.is_primary {
                "Primary Display"
            } else {
                "Secondary Display"
            };
            DisplayOutputRow {
                monitor_id: d.monitor_id.as_str().into(),
                title: format!("{} ({} · {})", d.monitor_id, name, role).into(),
                detail: format!(
                    "{}x{} {} Hz @ {},{} · {}% DPI",
                    d.width, d.height, d.refresh_hz, d.x, d.y, d.dpi_scale
                )
                .into(),
                is_virtual: d.is_virtual,
                is_primary: d.is_primary,
            }
        })
        .collect();
    s.set_display_outputs(ModelRc::from(Rc::new(VecModel::from(disp_rows))));
    let stream_rows: Vec<ActiveStreamRow> = snap
        .active_streams
        .iter()
        .map(|st| ActiveStreamRow {
            stream_id_str: st.stream_id.to_string().into(),
            title: st.title.as_str().into(),
            app_name: st.app_name.as_str().into(),
            direction: match (st.outbound, st.is_display) {
                (true, true) => "Extending Display",
                (false, true) => "Viewing Display",
                (true, false) => "Sending",
                (false, false) => "Viewing",
            }
            .into(),
            stats: format!(
                "{}x{} · {} fps · {}",
                st.width, st.height, st.fps, st.codec_name
            )
            .into(),
            game_locked: st.game_mouse_locked,
        })
        .collect();
    s.set_active_streams(ModelRc::from(Rc::new(VecModel::from(stream_rows))));
    s.set_has_connected_peer(has_peer);
    s.set_connected_peer_name(
        snap.connected_peer
            .as_ref()
            .map_or("the other PC", |p| p.display_name.as_str())
            .into(),
    );

    s.set_diag_rtt_text(rtt_text.into());
    let rtt_level = if !has_peer || d.rtt_us == 0 {
        -1
    } else if d.rtt_us < 5_000 {
        0
    } else if d.rtt_us < 20_000 {
        1
    } else {
        2
    };
    s.set_diag_rtt_level(rtt_level);
    let jitter_text = if !has_peer || d.rtt_us == 0 {
        "-- ms".into()
    } else {
        format!(
            "{} (avg {})",
            format_us_as_ms(d.jitter_us),
            format_us_as_ms(d.rtt_avg_us)
        )
    };
    s.set_diag_jitter_text(jitter_text.into());
    s.set_diag_input_state(
        if has_peer && !d.input_state.is_empty() {
            d.input_state.as_str()
        } else {
            "Standby"
        }
        .into(),
    );
    s.set_diag_net_quality(
        if d.network_quality.is_empty() {
            "Ethernet (1000 Hz / 1 ms)"
        } else {
            d.network_quality.as_str()
        }
        .into(),
    );
    s.set_diag_udp_stats(
        format!(
            "TX: {} • RX: {} • Drop: {}",
            d.udp_tx_packets, d.udp_rx_packets, d.udp_dropped_packets
        )
        .into(),
    );
    s.set_diag_tcp_stats(format!("TX: {} • RX: {}", d.tcp_tx_messages, d.tcp_rx_messages).into());
    s.set_diag_uptime_text(format!("{:02}:{:02}", d.uptime_secs / 60, d.uptime_secs % 60).into());
    s.set_diag_remote_endpoint(
        if d.remote_endpoint.is_empty() {
            "Not connected"
        } else {
            d.remote_endpoint.as_str()
        }
        .into(),
    );
    s.set_diag_clipboard_stats(
        format!(
            "Sent: {} • Recv: {}",
            d.clipboard_tx_count, d.clipboard_rx_count
        )
        .into(),
    );
    s.set_diag_clipboard_last(
        if d.clipboard_last_event.is_empty() {
            "Ready"
        } else {
            d.clipboard_last_event.as_str()
        }
        .into(),
    );
    s.set_diag_window_stats(
        format!(
            "{} windows • {} previews • {} icons",
            d.tracked_windows, d.cached_thumbnails, d.cached_icons
        )
        .into(),
    );

    if let Some(pending) = &snap.pending_pairing {
        s.set_has_pending_pairing(true);
        s.set_pending_pairing_confirmed(pending.confirmed);
        s.set_pending_pairing_title(
            if pending.incoming {
                format!("{} wants to pair with this PC", pending.display_name)
            } else {
                format!("Pairing with {}", pending.display_name)
            }
            .into(),
        );
        s.set_pending_tofu_code(pending.tofu_code.as_str().into());
        if cache.last_pairing_code.as_deref() != Some(&pending.tofu_code) {
            cache.last_pairing_code = Some(pending.tofu_code.clone());
            settings_visible.store(true, Ordering::Release);
            let _ = s.show();
        }
    } else {
        s.set_has_pending_pairing(false);
        s.set_pending_pairing_confirmed(false);
        s.set_pending_pairing_title("".into());
        s.set_pending_tofu_code("".into());
        cache.last_pairing_code = None;
    }

    if !cache.has_rendered_lists
        || cache.last_discovered != snap.discovered_peers
        || cache.last_paired != snap.paired_peers
    {
        render_filtered_peer_lists(
            s,
            &snap.discovered_peers,
            &snap.paired_peers,
            &cache.device_filter,
        );
        cache.last_discovered = snap.discovered_peers.clone();
        cache.last_paired = snap.paired_peers.clone();
    }

    if !cache.has_rendered_lists || cache.last_monitors != snap.monitors {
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
        cache.last_monitors = snap.monitors.clone();
    }
    cache.has_rendered_lists = true;

    let microphone = Sharing::of_microphone(&snap.local_devices, &snap.connected_peers);
    let gamepads = Sharing::of_gamepads(&snap.local_devices, &snap.connected_peers);
    if cache.last_sharing.as_ref() != Some(&(microphone.clone(), gamepads.clone())) {
        s.set_microphone_possible(microphone.possible);
        s.set_microphone_checks(check_rows(&microphone));
        s.set_gamepad_possible(gamepads.possible);
        s.set_gamepad_checks(check_rows(&gamepads));
        cache.last_sharing = Some((microphone, gamepads));
    }
    if cache.last_connected != snap.connected_peers {
        let rows: Vec<ConnectedPeerRow> = snap
            .connected_peers
            .iter()
            .map(|p| ConnectedPeerRow {
                name: p.display_name.as_str().into(),
                peer_hex: p.peer_id.short_hex().into(),
                edge: p.edge.map_or("", edge_label).into(),
                main: p.main,
                problem: p.problem.map_or("", problem_label).into(),
            })
            .collect();
        s.set_connected_peers(ModelRc::from(Rc::new(VecModel::from(rows))));
        cache.last_connected = snap.connected_peers.clone();
    }

    s.set_diag_last_error(snap.last_error.as_deref().unwrap_or("").into());
    if cache.last_logged_status.as_deref() != Some(snap.connection_status.as_str()) {
        cache.last_logged_status = Some(snap.connection_status.clone());
        push_diag_log(
            cache,
            d.uptime_secs,
            format!("STATUS {}", snap.connection_status),
        );
    }
    if cache.last_logged_profile.as_deref() != Some(snap.network_profile.as_str()) {
        cache.last_logged_profile = Some(snap.network_profile.clone());
        if snap.network_profile == "Public" {
            push_diag_log(
                cache,
                d.uptime_secs,
                "WARN Network profile is Public. Switch to Private for LAN pairing.".into(),
            );
        } else {
            push_diag_log(
                cache,
                d.uptime_secs,
                format!("NET Profile detected: {}", snap.network_profile),
            );
        }
    }

    let expired = !s.get_banner_is_error()
        && cache
            .banner_expires_at
            .is_some_and(|exp| std::time::Instant::now() >= exp);
    match next_notice(
        &s.get_banner_message(),
        cache.last_error_seen.as_deref(),
        snap.last_error.as_deref(),
        expired,
    ) {
        Some(NextNotice::Error(err)) => {
            push_diag_log(cache, d.uptime_secs, format!("ERROR {err}"));
            s.set_banner_message(err.into());
            s.set_banner_is_error(true);
            cache.banner_expires_at = None;
        }
        Some(NextNotice::Nothing) => {
            s.set_banner_message("".into());
            cache.banner_expires_at = None;
        }
        None => {}
    }
    cache.last_error_seen = snap.last_error.clone();

    let log_rows: Vec<SharedString> = cache
        .event_log
        .iter()
        .map(|entry| SharedString::from(entry.as_str()))
        .collect();
    s.set_diag_log_lines(ModelRc::from(Rc::new(VecModel::from(log_rows))));

    cache.latest_setup = Some(snap.clone());
}

#[derive(Debug, PartialEq)]
enum NextNotice<'a> {
    Error(&'a str),
    Nothing,
}

/// What the notice in the main window changes to, now that the last error is `error` and was
/// `seen` before. An error stays until it no longer applies or the user closes it.
fn next_notice<'a>(
    shown: &str,
    seen: Option<&str>,
    error: Option<&'a str>,
    expired: bool,
) -> Option<NextNotice<'a>> {
    match error {
        Some(error) if seen != Some(error) => Some(NextNotice::Error(error)),
        None if seen == Some(shown) => Some(NextNotice::Nothing),
        _ => expired.then_some(NextNotice::Nothing),
    }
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

async fn apply_latest_snapshot(
    client: &mut IpcClient,
    weak_settings: &slint::Weak<SettingsWindow>,
    cache: &Arc<Mutex<UiCache>>,
    settings_visible: &Arc<AtomicBool>,
) {
    if let Ok(IpcResponse::SetupState(snap)) = client.request(&IpcRequest::GetSetupState).await {
        let weak_s = weak_settings.clone();
        let cache = Arc::clone(cache);
        let visible = Arc::clone(settings_visible);
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(s) = weak_s.upgrade() {
                let mut guard = cache.lock().expect("ui cache mutex");
                apply_setup_snapshot(&s, &snap, &mut guard, &visible);
            }
        });
    }
}

fn check_rows(sharing: &Sharing) -> ModelRc<CheckRow> {
    let rows: Vec<CheckRow> = sharing
        .checks
        .iter()
        .map(|(check, text)| CheckRow {
            text: text.as_str().into(),
            level: match check {
                Check::Ok => 0,
                Check::Note => 1,
                Check::Missing => 2,
            },
        })
        .collect();
    ModelRc::from(Rc::new(VecModel::from(rows)))
}

fn driver_row(name: &str) -> DriverRow {
    use kvm_core::VddState;
    use kvm_drivers::{Driver, DriverState};
    let (title, needs, state) = match name {
        // Its maker asks for these words where other programs install it.
        "microphone" => (
            "Receive a microphone",
            "Needs VB-CABLE on this PC, from www.vb-cable.com. It is donationware, all participations are welcome",
            Driver::Microphone.state(),
        ),
        "gamepad" => (
            "Receive gamepads",
            "Needs ViGEmBus on this PC, from Nefarius. It is free and open source",
            Driver::Gamepad.state(),
        ),
        _ => (
            "Virtual monitor for sent apps",
            "Needs the Virtual Display Driver, which is free and open source",
            match kvm_stream::vdd_state() {
                VddState::NotInstalled | VddState::PackageDownloaded => DriverState::NotInstalled,
                _ => DriverState::Installed,
            },
        ),
    };
    let detail = match (state, name) {
        (DriverState::NotInstalled, _) => needs,
        (DriverState::NeedsRestart, _) => "Installed. Restart Windows to use it",
        (DriverState::Installed, "microphone") => {
            "Ready. Pick CABLE Output as the microphone in your programs (VB-CABLE, www.vb-cable.com)"
        }
        (DriverState::Installed, "gamepad") => "Ready, ViGEmBus is installed",
        (DriverState::Installed, _) => "The Virtual Display Driver is installed",
    };
    DriverRow {
        id: name.into(),
        title: title.into(),
        detail: detail.into(),
        installed: state != DriverState::NotInstalled,
        busy: false,
    }
}

/// Looks at the drivers again, unless it just did.
fn check_drivers(weak_settings: &slint::Weak<SettingsWindow>, cache: &Arc<Mutex<UiCache>>) {
    const RECENT: std::time::Duration = std::time::Duration::from_secs(5);
    {
        let mut guard = cache.lock().expect("ui cache mutex");
        if guard.changing_driver.is_some()
            || guard
                .drivers_checked
                .is_some_and(|at| at.elapsed() < RECENT)
        {
            return;
        }
        guard.drivers_checked = Some(std::time::Instant::now());
    }
    let (settings, cache) = (weak_settings.clone(), Arc::clone(cache));
    tokio::task::spawn_blocking(move || {
        let rows: Vec<DriverRow> = kvm_cli::DRIVER_NAMES.into_iter().map(driver_row).collect();
        cache.lock().expect("ui cache mutex").drivers = rows;
        show_drivers(&settings, &cache);
    });
}

fn show_drivers(weak_settings: &slint::Weak<SettingsWindow>, cache: &Arc<Mutex<UiCache>>) {
    let (settings, cache) = (weak_settings.clone(), Arc::clone(cache));
    let _ = slint::invoke_from_event_loop(move || {
        let Some(s) = settings.upgrade() else { return };
        let mut guard = cache.lock().expect("ui cache mutex");
        let rows: Vec<DriverRow> = guard
            .drivers
            .iter()
            .map(|row| DriverRow {
                busy: guard.changing_driver.as_deref() == Some(row.id.as_str()),
                ..row.clone()
            })
            .collect();
        if guard.drivers_shown != rows {
            guard.drivers_shown = rows.clone();
            for row in rows {
                match row.id.as_str() {
                    "microphone" => s.set_microphone_driver(row),
                    "gamepad" => s.set_gamepad_driver(row),
                    _ => s.set_monitor_driver(row),
                }
            }
        }
    });
}

/// Tells the settings window whether the firewall keeps other PCs out.
fn show_firewall(weak_settings: &slint::Weak<SettingsWindow>, public: bool) {
    let blocked = kvm_drivers::firewall_blocks_us(public).unwrap_or_else(|err| {
        tracing::debug!(err, "firewall state");
        false
    });
    let _ = weak_settings.upgrade_in_event_loop(move |s| s.set_firewall_blocked(blocked));
}

/// Keeps looking while the settings window is open and no PC is connected. The first look waits,
/// because Windows itself may be asking about the network right after the start.
fn watch_firewall(
    weak_settings: slint::Weak<SettingsWindow>,
    cache: Arc<Mutex<UiCache>>,
    settings_visible: Arc<AtomicBool>,
) {
    const EVERY: std::time::Duration = std::time::Duration::from_secs(10);
    std::thread::Builder::new()
        .name("yestkvm-firewall".into())
        .spawn(move || {
            loop {
                std::thread::sleep(EVERY);
                if !settings_visible.load(Ordering::Acquire) {
                    continue;
                }
                let public = {
                    let guard = cache.lock().expect("ui cache mutex");
                    guard
                        .latest_setup
                        .as_ref()
                        .filter(|setup| setup.connected_peers.is_empty())
                        .map(|setup| setup.network_profile == "Public")
                };
                if let Some(public) = public {
                    show_firewall(&weak_settings, public);
                }
            }
        })
        .expect("spawn firewall thread");
}

fn connected_peer(cache: &Mutex<UiCache>, short_id: &str) -> Option<PeerId> {
    let guard = cache.lock().expect("ui cache mutex");
    let peers = &guard.latest_setup.as_ref()?.connected_peers;
    let peer = peers.iter().find(|p| p.peer_id.short_hex() == short_id)?;
    Some(peer.peer_id)
}

fn paired_peer(cache: &Mutex<UiCache>, id: &str) -> Option<PeerId> {
    let guard = cache.lock().expect("ui cache mutex");
    let peers = &guard.latest_setup.as_ref()?.paired_peers;
    let is_it = |p: &&PeerSummary| p.peer_id.short_hex() == id || p.peer_id.to_string() == id;
    Some(peers.iter().find(is_it)?.peer_id)
}

/// Apps to list for streaming: those on this PC, then those on the connected PC.
fn streamable_windows(
    local_peer: PeerId,
    connected_peer: Option<PeerId>,
    active_streams: &[kvm_ipc::ActiveStreamIpcItem],
    windows: Vec<WindowInfo>,
) -> (Vec<LocalWindowRow>, Vec<LocalWindowRow>) {
    const MOST: usize = 20;
    // The other PC lists the window that shows our app under the app's own name.
    let ours_shown_there = |w: &WindowInfo| {
        active_streams
            .iter()
            .any(|s| s.outbound && s.app_name == w.app_name && s.title == w.title)
    };
    let (local, others): (Vec<_>, Vec<_>) = windows
        .into_iter()
        .filter(|w| !kvm_daemon::runtime::is_own_window(&w.app_name, &w.title))
        .partition(|w| w.peer_id == local_peer);
    let row = |w: WindowInfo| LocalWindowRow {
        window_id_str: w.window_id.0.to_string().into(),
        app_name: w.app_name.into(),
        title: w.title.into(),
    };
    (
        local.into_iter().take(MOST).map(row).collect(),
        others
            .into_iter()
            .filter(|w| Some(w.peer_id) == connected_peer && !ours_shown_there(w))
            .take(MOST)
            .map(row)
            .collect(),
    )
}

async fn send_ipc_command(
    cmd: UiCommand,
    weak_settings: &slint::Weak<SettingsWindow>,
    weak_overlay: &slint::Weak<UnifiedOverlay>,
    cache: &Arc<Mutex<UiCache>>,
    settings_visible: &Arc<AtomicBool>,
    overlay_visible: &Arc<AtomicBool>,
    overlay_shown_once: &Arc<AtomicBool>,
) {
    match cmd {
        UiCommand::RefreshSetupState => {
            if settings_visible.load(Ordering::Acquire) {
                check_drivers(weak_settings, cache);
            }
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
                let (local_windows, peer_windows) = if snap.window_streaming_enabled
                    && let Ok(IpcResponse::Windows(wins)) = client
                        .request(&IpcRequest::ListWindows {
                            filter: String::new(),
                        })
                        .await
                {
                    streamable_windows(
                        snap.local_peer_id,
                        snap.connected_peer.as_ref().map(|p| p.peer_id),
                        &snap.active_streams,
                        wins,
                    )
                } else {
                    Default::default()
                };
                let weak_s = weak_settings.clone();
                let cache_ref = Arc::clone(cache);
                let vis_ref = Arc::clone(settings_visible);
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(s) = weak_s.upgrade() else { return };
                    let mut guard = cache_ref.lock().expect("ui cache mutex");
                    apply_setup_snapshot(&s, &snap, &mut guard, &vis_ref);
                    s.set_local_stream_windows(ModelRc::from(Rc::new(VecModel::from(
                        local_windows,
                    ))));
                    s.set_peer_stream_windows(ModelRc::from(Rc::new(VecModel::from(peer_windows))));
                });
            }
        }
        UiCommand::ProbeLatency => {
            if let Ok(mut client) = IpcClient::connect(DEFAULT_IPC_ENDPOINT).await {
                match client.request(&IpcRequest::ProbeLatency).await {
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
        UiCommand::PanicReclaim => {
            if let Ok(mut client) = IpcClient::connect(DEFAULT_IPC_ENDPOINT).await
                && let Ok(IpcResponse::Ok { message }) =
                    client.request(&IpcRequest::PanicReclaim).await
            {
                set_settings_banner(weak_settings, cache, message, false);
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
                        guard.desired_checks.1 = cfg.clipboard_enabled;
                        guard.banner_expires_at =
                            Some(std::time::Instant::now() + std::time::Duration::from_secs(4));
                    }
                    if let Some(s) = weak_s.upgrade() {
                        s.set_clipboard_enabled(cfg.clipboard_enabled);
                        s.set_banner_is_error(false);
                        s.set_banner_message(
                            if cfg.clipboard_enabled {
                                "Shared clipboard turned on."
                            } else {
                                "Shared clipboard paused."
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
                        guard.desired_checks.0 = cfg.unified_alt_tab;
                        guard.banner_expires_at =
                            Some(std::time::Instant::now() + std::time::Duration::from_secs(4));
                    }
                    if let Some(s) = weak_s.upgrade() {
                        s.set_unified_alt_tab(cfg.unified_alt_tab);
                        s.set_banner_is_error(false);
                        s.set_banner_message(
                            if cfg.unified_alt_tab {
                                "Unified Alt+Tab turned on."
                            } else {
                                "Unified Alt+Tab turned off. Using Windows Alt+Tab."
                            }
                            .into(),
                        );
                    }
                });
            }
        }
        UiCommand::SetOption(name, value) => {
            let Ok(mut client) = IpcClient::connect(DEFAULT_IPC_ENDPOINT).await else {
                return;
            };
            let Ok(IpcResponse::Config(cfg)) = client.request(&IpcRequest::GetConfig).await else {
                return;
            };
            let mut options = cfg.options;
            let result = match options.set(&name, &value) {
                Ok(()) => match client.request(&IpcRequest::SetOptions(options)).await {
                    Ok(IpcResponse::Error(err)) => Err(err),
                    Ok(_) => Ok(()),
                    Err(err) => Err(err.to_string()),
                },
                Err(err) => Err(err),
            };
            match result {
                Ok(()) => set_settings_banner(weak_settings, cache, "Saved.".into(), false),
                Err(err) => set_settings_banner(weak_settings, cache, err, true),
            }
        }
        UiCommand::SetMouseScale {
            dpi_scaling_enabled,
            sensitivity_pct,
        } => {
            if let Ok(mut client) = IpcClient::connect(DEFAULT_IPC_ENDPOINT).await
                && let Ok(IpcResponse::Config(cfg)) = client
                    .request(&IpcRequest::SetMouseScale {
                        dpi_scaling_enabled,
                        sensitivity_pct,
                    })
                    .await
            {
                let weak_s = weak_settings.clone();
                let cache_ref = Arc::clone(cache);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Ok(mut guard) = cache_ref.lock() {
                        guard.desired_checks.2 = cfg.dpi_scaling_enabled;
                        guard.last_synced_sensitivity_pct = Some(cfg.mouse_sensitivity_pct);
                        guard.banner_expires_at =
                            Some(std::time::Instant::now() + std::time::Duration::from_secs(4));
                    }
                    if let Some(s) = weak_s.upgrade() {
                        s.set_dpi_scaling_enabled(cfg.dpi_scaling_enabled);
                        s.set_mouse_sensitivity_pct(i32::from(cfg.mouse_sensitivity_pct));
                        s.set_sensitivity_input_text(cfg.mouse_sensitivity_pct.to_string().into());
                        s.set_banner_is_error(false);
                        s.set_banner_message(
                            format!(
                                "Pointer speed: {}% • Auto DPI: {} (saved).",
                                cfg.mouse_sensitivity_pct,
                                if cfg.dpi_scaling_enabled { "ON" } else { "OFF" }
                            )
                            .into(),
                        );
                    }
                });
            }
        }
        UiCommand::SetCursorLocked(locked) => {
            if let Ok(mut client) = IpcClient::connect(DEFAULT_IPC_ENDPOINT).await
                && let Ok(IpcResponse::Config(cfg)) = client
                    .request(&IpcRequest::SetCursorLocked { locked })
                    .await
            {
                let weak_s = weak_settings.clone();
                let cache_ref = Arc::clone(cache);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Ok(mut guard) = cache_ref.lock() {
                        guard.desired_checks.3 = cfg.cursor_locked;
                        guard.banner_expires_at =
                            Some(std::time::Instant::now() + std::time::Duration::from_secs(4));
                    }
                    if let Some(s) = weak_s.upgrade() {
                        s.set_cursor_locked(cfg.cursor_locked);
                        s.set_banner_is_error(false);
                        s.set_banner_message(
                            if cfg.cursor_locked {
                                "Cursor locked to this PC. Edge switching paused."
                            } else {
                                "Cursor unlocked. Edge switching resumed."
                            }
                            .into(),
                        );
                    }
                });
            }
        }
        UiCommand::SetDirectP2p(enabled) => {
            if enabled {
                // One PC that lets the other one in is enough, so go on without it too.
                match tokio::task::spawn_blocking(kvm_drivers::allow_direct_link).await {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => tracing::warn!(err, "firewall rule for direct Wi-Fi"),
                    Err(err) => tracing::warn!(%err, "firewall rule for direct Wi-Fi"),
                }
            }
            if let Ok(mut client) = IpcClient::connect(DEFAULT_IPC_ENDPOINT).await {
                match client.request(&IpcRequest::SetDirectP2p { enabled }).await {
                    Ok(IpcResponse::Config(cfg)) => {
                        let weak_s = weak_settings.clone();
                        let cache_ref = Arc::clone(cache);
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Ok(mut guard) = cache_ref.lock() {
                                guard.desired_p2p.1 = cfg.p2p_enabled || cfg.p2p_active;
                                guard.banner_expires_at = Some(
                                    std::time::Instant::now() + std::time::Duration::from_secs(4),
                                );
                            }
                            if let Some(s) = weak_s.upgrade() {
                                s.set_p2p_enabled(cfg.p2p_enabled);
                                s.set_p2p_active(cfg.p2p_active);
                                s.set_banner_is_error(false);
                                s.set_banner_message(
                                    if enabled {
                                        "Connecting over direct Wi-Fi..."
                                    } else {
                                        "Direct Wi-Fi is off."
                                    }
                                    .into(),
                                );
                            }
                        });
                    }
                    Ok(IpcResponse::Error(err)) => {
                        set_settings_banner(weak_settings, cache, err, true);
                    }
                    _ => {}
                }
            }
        }
        UiCommand::ScanDirectLink => {
            if let Ok(mut client) = IpcClient::connect(DEFAULT_IPC_ENDPOINT).await
                && let Ok(IpcResponse::SetupState(snap)) =
                    client.request(&IpcRequest::ScanDirectLink).await
            {
                let weak_s = weak_settings.clone();
                let cache_ref = Arc::clone(cache);
                let vis_ref = Arc::clone(settings_visible);
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(s) = weak_s.upgrade() else { return };
                    let mut guard = cache_ref.lock().expect("ui cache mutex");
                    apply_setup_snapshot(&s, &snap, &mut guard, &vis_ref);
                    drop(guard);
                    set_settings_banner(
                        &weak_s,
                        &cache_ref,
                        format!("Wi-Fi Direct scan: {}", snap.p2p_status_text),
                        !snap.p2p_local_supported,
                    );
                });
            }
        }
        UiCommand::SetWindowStreaming {
            enabled,
            drag_to_stream,
            quality_preset,
        } => {
            if let Ok(mut client) = IpcClient::connect(DEFAULT_IPC_ENDPOINT).await {
                match client
                    .request(&IpcRequest::SetWindowStreaming {
                        enabled,
                        drag_to_stream,
                        quality_preset,
                    })
                    .await
                {
                    Ok(IpcResponse::Config(cfg)) => {
                        let weak_s = weak_settings.clone();
                        let cache_ref = Arc::clone(cache);
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Ok(mut guard) = cache_ref.lock() {
                                guard.banner_expires_at = Some(
                                    std::time::Instant::now() + std::time::Duration::from_secs(4),
                                );
                            }
                            if let Some(s) = weak_s.upgrade() {
                                s.set_window_streaming_enabled(cfg.window_streaming_enabled);
                                s.set_drag_to_stream_enabled(cfg.drag_to_stream_enabled);
                                show_stream_quality(&s, &cfg.stream_quality_preset);
                                s.set_banner_is_error(false);
                                s.set_banner_message(
                                    if cfg.window_streaming_enabled {
                                        format!(
                                            "Streaming on (preset: {}, drag to edge: {}).",
                                            cfg.stream_quality_preset,
                                            if cfg.drag_to_stream_enabled {
                                                "ON"
                                            } else {
                                                "OFF"
                                            }
                                        )
                                    } else {
                                        "Streaming turned off.".into()
                                    }
                                    .into(),
                                );
                            }
                        });
                    }
                    Ok(IpcResponse::Error(err)) => {
                        set_settings_banner(weak_settings, cache, err, true);
                    }
                    _ => {}
                }
            }
        }
        UiCommand::StartWindowStream(window_id) => {
            if let Ok(mut client) = IpcClient::connect(DEFAULT_IPC_ENDPOINT).await {
                match client
                    .request(&IpcRequest::StartWindowStream { window_id })
                    .await
                {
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
        UiCommand::OpenPeerWindow(window_id) => {
            if let Ok(mut client) = IpcClient::connect(DEFAULT_IPC_ENDPOINT).await {
                match client
                    .request(&IpcRequest::OpenPeerWindow { window_id })
                    .await
                {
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
        UiCommand::StartDisplayStream(monitor_id) => {
            if let Ok(mut client) = IpcClient::connect(DEFAULT_IPC_ENDPOINT).await {
                match client
                    .request(&IpcRequest::StartDisplayStream { monitor_id })
                    .await
                {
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
        UiCommand::RefreshDisplayOutputs => {
            if let Ok(mut client) = IpcClient::connect(DEFAULT_IPC_ENDPOINT).await {
                match client.request(&IpcRequest::RefreshDisplayOutputs).await {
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
        // Driver install and display changes take seconds; run them beside the command loop.
        UiCommand::ChangeDriver(name, install) => {
            let (settings, cache, visible) = (
                weak_settings.clone(),
                Arc::clone(cache),
                Arc::clone(settings_visible),
            );
            show_drivers(&settings, &cache);
            tokio::spawn(async move {
                let result = kvm_cli::change_driver(&name, install).await;
                {
                    let mut guard = cache.lock().expect("ui cache mutex");
                    guard.changing_driver = None;
                    guard.drivers_checked = None;
                }
                check_drivers(&settings, &cache);
                if let Ok(mut client) = IpcClient::connect(DEFAULT_IPC_ENDPOINT).await {
                    let _ = client.request(&IpcRequest::RefreshDisplayOutputs).await;
                    apply_latest_snapshot(&mut client, &settings, &cache, &visible).await;
                }
                let is_error = result.is_err();
                let message = result.unwrap_or_else(|err| err);
                set_settings_banner(&settings, &cache, message, is_error);
            });
        }
        cmd @ (UiCommand::ExtendVdd | UiCommand::DetachVdd) => {
            let request = if matches!(cmd, UiCommand::ExtendVdd) {
                IpcRequest::ExtendVirtualDisplay
            } else {
                IpcRequest::DetachVirtualDisplay
            };
            let (settings, cache, visible) = (
                weak_settings.clone(),
                Arc::clone(cache),
                Arc::clone(settings_visible),
            );
            tokio::spawn(async move {
                let Ok(mut client) = IpcClient::connect(DEFAULT_IPC_ENDPOINT).await else {
                    return;
                };
                match client.request(&request).await {
                    Ok(IpcResponse::Ok { message }) => {
                        set_settings_banner(&settings, &cache, message, false);
                    }
                    Ok(IpcResponse::Error(err)) => {
                        set_settings_banner(&settings, &cache, err, true);
                    }
                    _ => {}
                }
                apply_latest_snapshot(&mut client, &settings, &cache, &visible).await;
            });
        }
        UiCommand::StopWindowStream(stream_id) => {
            if let Ok(mut client) = IpcClient::connect(DEFAULT_IPC_ENDPOINT).await {
                match client
                    .request(&IpcRequest::StopWindowStream { stream_id })
                    .await
                {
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
        UiCommand::DisconnectPeer(short_id) => {
            let peer_id = connected_peer(cache, &short_id);
            if let Ok(mut client) = IpcClient::connect(DEFAULT_IPC_ENDPOINT).await {
                match client
                    .request(&IpcRequest::DisconnectPeer { peer_id })
                    .await
                {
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
        UiCommand::WakePeer(short_id) => {
            let Some(peer_id) = paired_peer(cache, &short_id) else {
                return;
            };
            if let Ok(mut client) = IpcClient::connect(DEFAULT_IPC_ENDPOINT).await {
                match client.request(&IpcRequest::WakePeer { peer_id }).await {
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
        UiCommand::UnpairPeer(prefix) => {
            let Some(peer_id) = paired_peer(cache, &prefix) else {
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
        UiCommand::SetQuickEdge(short_id, edge) => {
            let picked = connected_peer(cache, &short_id);
            let link_params = {
                let guard = cache.lock().expect("ui cache mutex");
                guard.latest_setup.as_ref().and_then(|snap| {
                    let local_mon = snap
                        .monitors
                        .iter()
                        .find(|m| m.peer_id == snap.local_peer_id)?;
                    let target_peer = picked
                        .or_else(|| snap.connected_peer.as_ref().map(|p| p.peer_id))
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
                    "Connect to another PC first before picking a screen edge.".into(),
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
                let mut items: Vec<OverlayWindowItem> =
                    windows.iter().map(OverlayWindowItem::from).collect();
                if let Ok(IpcResponse::StreamedWindows {
                    local_peer_id,
                    windows,
                }) = client.request(&IpcRequest::ListStreamedWindows).await
                {
                    kvm_ipc::mark_streamed(&mut items, local_peer_id, &windows);
                }
                let missing = {
                    let guard = cache.lock().expect("ui cache mutex");
                    collect_missing_image_hashes(&items, &guard)
                };
                let mut fetched = Vec::new();
                for hash in missing {
                    if let Ok(IpcResponse::Icon {
                        hash: h,
                        width,
                        height,
                        rgba,
                    }) = client.request(&IpcRequest::GetIcon { hash }).await
                    {
                        fetched.push((h, width, height, rgba));
                    }
                }

                let cache_ref = Arc::clone(cache);
                let weak_o = weak_overlay.clone();
                let vis_o = Arc::clone(overlay_visible);
                let shown_once = Arc::clone(overlay_shown_once);
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak_o.upgrade() else { return };
                    let mut guard = cache_ref.lock().expect("ui cache mutex");
                    if guard.icons.len() + fetched.len() > 384 {
                        guard.icons.clear();
                    }
                    for (h, w, h_px, rgba) in fetched {
                        guard.icons.insert(h, (w, h_px, rgba));
                    }
                    guard.query.clear();
                    guard.selected_index = usize::from(items.len() >= 2);
                    guard.entries = items;
                    let visible = apply_ui_snapshot(&ui, &mut guard);
                    let height = compute_overlay_height(visible, !guard.query.is_empty());
                    show_overlay_window(&ui, OVERLAY_WIDTH_PX, height, &vis_o, &shown_once);
                });
            }
        }
        UiCommand::FetchImages(hashes) => {
            if hashes.is_empty() {
                return;
            }
            if let Ok(mut client) = IpcClient::connect(DEFAULT_IPC_ENDPOINT).await {
                let mut fetched = Vec::new();
                for hash in hashes {
                    if let Ok(IpcResponse::Icon {
                        hash: h,
                        width,
                        height,
                        rgba,
                    }) = client.request(&IpcRequest::GetIcon { hash }).await
                    {
                        fetched.push((h, width, height, rgba));
                    }
                }
                if fetched.is_empty() {
                    return;
                }
                let cache_ref = Arc::clone(cache);
                let weak_o = weak_overlay.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak_o.upgrade() else { return };
                    let mut guard = cache_ref.lock().expect("ui cache mutex");
                    if guard.icons.len() + fetched.len() > 384 {
                        guard.icons.clear();
                    }
                    for (h, w, h_px, rgba) in fetched {
                        guard.icons.insert(h, (w, h_px, rgba));
                    }
                    if !guard.entries.is_empty() {
                        let _ = apply_ui_snapshot(&ui, &mut guard);
                    }
                });
            }
        }
    }
}

fn show_overlay_window(
    ui: &UnifiedOverlay,
    width_logical: i32,
    height_logical: i32,
    overlay_visible: &Arc<AtomicBool>,
    overlay_shown_once: &Arc<AtomicBool>,
) {
    overlay_visible.store(true, Ordering::Release);
    ui.set_paint_nonce(ui.get_paint_nonce().wrapping_add(1));
    #[cfg(target_os = "windows")]
    {
        let (x, y, phys_w, phys_h) =
            win32_overlay::compute_overlay_rect_on_active_monitor(width_logical, height_logical);
        ui.window().set_size(slint::PhysicalSize::new(
            phys_w.max(1) as u32,
            phys_h.max(1) as u32,
        ));
        // Transition Slint's WinitWindowAdapter out of WindowVisibility::Hidden at least once via
        // `ui.show()`, otherwise WinitWindowAdapter::draw() and request_redraw() abort early and
        // softbuffer leaves a transparent DWM frame.
        if !overlay_shown_once.swap(true, Ordering::AcqRel)
            || win32_overlay::extract_hwnd(ui.window()).is_none()
        {
            ui.window().set_position(slint::PhysicalPosition::new(x, y));
            let _ = ui.show();
        }
        if let Some(hwnd) = win32_overlay::extract_hwnd(ui.window()) {
            let ms =
                win32_overlay::show_overlay_on_active_monitor(hwnd, width_logical, height_logical);
            ui.set_latency_text(format!("{ms:.2} ms").into());
            ui.window().request_redraw();
            let weak = ui.as_weak();
            let vis = Arc::clone(overlay_visible);
            slint::Timer::single_shot(std::time::Duration::from_millis(16), move || {
                if vis.load(Ordering::Acquire)
                    && let Some(u) = weak.upgrade()
                {
                    if let Some(h) = win32_overlay::extract_hwnd(u.window()) {
                        let _ = win32_overlay::show_overlay_on_active_monitor(
                            h,
                            width_logical,
                            height_logical,
                        );
                    }
                    u.set_paint_nonce(u.get_paint_nonce().wrapping_add(1));
                    u.window().request_redraw();
                }
            });
            return;
        }
        let weak = ui.as_weak();
        let vis = Arc::clone(overlay_visible);
        slint::Timer::single_shot(std::time::Duration::from_millis(16), move || {
            if let Some(u) = weak.upgrade()
                && let Some(hwnd) = win32_overlay::extract_hwnd(u.window())
            {
                if vis.load(Ordering::Acquire) {
                    let ms = win32_overlay::show_overlay_on_active_monitor(
                        hwnd,
                        width_logical,
                        height_logical,
                    );
                    u.set_latency_text(format!("{ms:.2} ms").into());
                    u.set_paint_nonce(u.get_paint_nonce().wrapping_add(1));
                    u.window().request_redraw();
                } else {
                    win32_overlay::hide_overlay(hwnd);
                }
            }
        });
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = overlay_shown_once;
        ui.window().set_size(slint::LogicalSize::new(
            width_logical as f32,
            height_logical as f32,
        ));
        let _ = ui.show();
        ui.window().request_redraw();
    }
}

fn hide_overlay_window(ui: &UnifiedOverlay, overlay_visible: &Arc<AtomicBool>) {
    overlay_visible.store(false, Ordering::Release);
    #[cfg(target_os = "windows")]
    if let Some(hwnd) = win32_overlay::extract_hwnd(ui.window()) {
        win32_overlay::hide_overlay(hwnd);
        return;
    }
    let _ = ui.hide();
}

/// Applies the Windows 11 white titlebar and split big/small Y-Bridge icons when `SettingsWindow`
/// has a native HWND.
#[cfg(target_os = "windows")]
fn style_settings_window_chrome(settings: &SettingsWindow) -> bool {
    let Some(hwnd) = win32_overlay::extract_hwnd(settings.window()) else {
        return false;
    };
    win32_overlay::apply_windows_light_titlebar(hwnd);
    let (bw, bh, app_icon) = tray::load_brand_app_icon_rgba();
    let (sw, sh, small_icon) = tray::load_brand_logo_light_small_rgba();
    win32_overlay::set_window_icon_split_rgba(hwnd, &app_icon, bw, bh, &small_icon, sw, sh);
    true
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let (launched_elevated, after_pid) = elevation::take_launch_flags(&mut args);
    let start_minimized = match classify_launch_mode(&args) {
        LaunchMode::Version => {
            #[cfg(target_os = "windows")]
            win32_overlay::attach_parent_console_if_present();
            println!("yestkvm {VERSION}");
            return;
        }
        LaunchMode::Check => {
            #[cfg(target_os = "windows")]
            win32_overlay::attach_parent_console_if_present();
            verify_headless_self_check();
            return;
        }
        LaunchMode::Daemon(daemon_args) => {
            match kvm_daemon::runtime::DaemonArgs::parse_from(daemon_args) {
                Ok(cfg) => {
                    if cfg.version {
                        #[cfg(target_os = "windows")]
                        win32_overlay::attach_parent_console_if_present();
                        println!("yestkvm-daemon {VERSION}");
                        return;
                    }
                    if cfg.check {
                        #[cfg(target_os = "windows")]
                        win32_overlay::attach_parent_console_if_present();
                        match kvm_daemon::runtime::verify_self_check() {
                            Ok(count) => {
                                println!("yestkvm-daemon {VERSION} self-check ok (windows={count})")
                            }
                            Err(err) => {
                                eprintln!("yestkvm-daemon self-check failed: {err}");
                                std::process::exit(1);
                            }
                        }
                        return;
                    }
                    #[cfg(target_os = "windows")]
                    win32_overlay::enable_per_monitor_dpi_awareness();
                    kvm_daemon::runtime::run_daemon_blocking(cfg);
                }
                Err(err) => {
                    #[cfg(target_os = "windows")]
                    win32_overlay::attach_parent_console_if_present();
                    eprintln!("{err}");
                    std::process::exit(2);
                }
            }
            return;
        }
        LaunchMode::Cli(cli_args) => {
            #[cfg(target_os = "windows")]
            win32_overlay::attach_parent_console_if_present();
            let code = kvm_cli::run_cli(cli_args);
            if code != 0 {
                std::process::exit(code);
            }
            return;
        }
        LaunchMode::Gui { start_minimized } => start_minimized,
    };

    kvm_daemon::log_file::start_logging("window");

    // Switching to administrator: let the copy without those rights finish quitting first.
    if let Some(pid) = after_pid {
        elevation::wait_for_exit(pid, Duration::from_secs(20));
    }
    // Before Windows asks for administrator rights, which the open copy may have already.
    let Some(running) = Running::claim() else {
        if !start_minimized {
            Running::show_other();
        }
        return;
    };
    if !launched_elevated && elevation::run_as_admin_wanted() && !elevation::is_elevated() {
        let mut args = args.clone();
        args.push(elevation::after_this_process());
        match elevation::relaunch_elevated(&args) {
            elevation::Relaunch::Started => return,
            elevation::Relaunch::Declined => {
                tracing::warn!("administrator prompt declined; running without admin rights");
            }
            elevation::Relaunch::Failed(err) => {
                tracing::warn!(%err, "could not restart as administrator");
            }
        }
    }

    // Version 1.0, or a daemon without a window.
    let mut existing_instance = try_activate_existing_instance(!start_minimized);
    if matches!(existing_instance.as_deref(), Some("headless")) {
        std::thread::sleep(Duration::from_millis(200));
        existing_instance = try_activate_existing_instance(false);
    }
    if matches!(existing_instance.as_deref(), Some("shown")) {
        return;
    }
    let (mut isolated_daemon, daemon_spawn_err) = if existing_instance.is_none() {
        match spawn_isolated_daemon_child() {
            Ok(guard) => (Some(guard), None),
            Err(err) => (None, Some(err)),
        }
    } else {
        (None, None)
    };

    #[cfg(target_os = "windows")]
    win32_overlay::enable_per_monitor_dpi_awareness();

    // Create SettingsWindow first so Windows treats "Yest KVM"
    // as the primary window rather than the hidden Alt+Tab overlay.
    let settings_visible = Arc::new(AtomicBool::new(!start_minimized));
    let settings = SettingsWindow::new().expect("initialize Slint SettingsWindow");
    {
        let (lw, lh, lrgba) = tray::load_brand_logo_light_rgba();
        let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&lrgba, lw, lh);
        settings.set_brand_logo(Image::from_rgba8(buf));
    }
    settings.set_run_as_admin(elevation::run_as_admin_wanted());
    settings.set_is_elevated(elevation::is_elevated());
    settings.set_start_with_windows(startup::is_on());
    settings.set_update_installs(kvm_update::installed_here());
    settings.set_update_check(updates::wanted());
    if args.iter().any(|a| a == UPDATED_ARG) {
        // Stays until it is closed.
        settings.set_banner_message(
            format!("Yest KVM is now version {VERSION}. Update the other PC too.").into(),
        );
    }
    settings.window().on_close_requested({
        let weak_s = settings.as_weak();
        let vis = Arc::clone(&settings_visible);
        move || {
            vis.store(false, Ordering::Release);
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
    let initial_styled = if !start_minimized {
        style_settings_window_chrome(&settings)
    } else {
        false
    };
    #[cfg(not(target_os = "windows"))]
    let initial_styled = false;

    // Defer realizing UnifiedOverlay until inside the running Slint event loop so
    // explorer.exe never registers a phantom "yestkvm Task Switcher" window at startup.
    let overlay_visible = Arc::new(AtomicBool::new(false));
    let overlay_shown_once = Arc::new(AtomicBool::new(false));
    let overlay = UnifiedOverlay::new().expect("initialize Slint UnifiedOverlay window");

    let settings_styled = std::rc::Rc::new(std::cell::Cell::new(initial_styled));
    #[cfg(target_os = "windows")]
    {
        let weak_style_s = settings.as_weak();
        let weak_prewarm_o = overlay.as_weak();
        let styled_flag = std::rc::Rc::clone(&settings_styled);
        let shown_once_boot = Arc::clone(&overlay_shown_once);
        let vis_o_boot = Arc::clone(&overlay_visible);
        slint::Timer::single_shot(std::time::Duration::from_millis(16), move || {
            if !styled_flag.get()
                && let Some(s) = weak_style_s.upgrade()
                && style_settings_window_chrome(&s)
            {
                styled_flag.set(true);
            }
            if !shown_once_boot.swap(true, Ordering::AcqRel)
                && let Some(o) = weak_prewarm_o.upgrade()
            {
                let prev_fg = win32_overlay::current_foreground_window();
                o.window()
                    .set_position(slint::PhysicalPosition::new(-32000, -32000));
                let _ = o.show();
                if let Some(hwnd) = win32_overlay::extract_hwnd(o.window())
                    && !vis_o_boot.load(Ordering::Acquire)
                {
                    win32_overlay::configure_non_activating_overlay(hwnd);
                }
                if let Some(fg) = prev_fg {
                    win32_overlay::restore_foreground_window(fg);
                }
                let weak_after = o.as_weak();
                let vis_o_after = Arc::clone(&vis_o_boot);
                slint::Timer::single_shot(std::time::Duration::from_millis(48), move || {
                    if !vis_o_after.load(Ordering::Acquire)
                        && let Some(o_after) = weak_after.upgrade()
                        && let Some(hwnd) = win32_overlay::extract_hwnd(o_after.window())
                    {
                        win32_overlay::ensure_overlay_excluded_from_taskbar(hwnd);
                    }
                });
            }
        });
    }

    let tray_handle = match tray::TrayHandle::create() {
        Ok(handle) => Some(handle),
        Err(err) => {
            tracing::warn!(%err, "system tray icon unavailable in current desktop session");
            None
        }
    };

    let cache = Arc::new(Mutex::new(UiCache::default()));
    let weak_ui = overlay.as_weak();
    let weak_settings = settings.as_weak();
    let cache_bg = Arc::clone(&cache);
    let (cmd_tx, cmd_rx) = flume::unbounded::<UiCommand>();

    let cmd_thread_settings = weak_settings.clone();
    let cmd_thread_overlay = weak_ui.clone();
    let cmd_thread_cache = Arc::clone(&cache);
    let cmd_thread_vis = Arc::clone(&settings_visible);
    let cmd_thread_overlay_vis = Arc::clone(&overlay_visible);
    let cmd_thread_overlay_shown = Arc::clone(&overlay_shown_once);
    let initial_cmd_tx = cmd_tx.clone();
    std::thread::Builder::new()
        .name("yestkvm-ui-cmd".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build UI command runtime");
            rt.block_on(async move {
                if let Some(err_msg) = daemon_spawn_err {
                    set_settings_banner(&cmd_thread_settings, &cmd_thread_cache, err_msg, true);
                } else if let Err(msg) = wait_for_ipc_ready().await {
                    set_settings_banner(&cmd_thread_settings, &cmd_thread_cache, msg, false);
                }
                let _ = initial_cmd_tx.send(UiCommand::RefreshSetupState);
                while let Ok(cmd) = cmd_rx.recv_async().await {
                    send_ipc_command(
                        cmd,
                        &cmd_thread_settings,
                        &cmd_thread_overlay,
                        &cmd_thread_cache,
                        &cmd_thread_vis,
                        &cmd_thread_overlay_vis,
                        &cmd_thread_overlay_shown,
                    )
                    .await;
                }
            });
        })
        .expect("spawn UI command thread");

    watch_firewall(
        weak_settings.clone(),
        Arc::clone(&cache),
        Arc::clone(&settings_visible),
    );

    let updates = updates::Updates::start(weak_settings.clone(), Arc::clone(&cache));

    let ipc_cmd_tx = cmd_tx.clone();
    let ipc_settings = weak_settings.clone();
    let ipc_settings_vis = Arc::clone(&settings_visible);
    let ipc_overlay_vis = Arc::clone(&overlay_visible);
    let ipc_overlay_shown = Arc::clone(&overlay_shown_once);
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
                                let weak_s = ipc_settings.clone();
                                let vis_s = Arc::clone(&ipc_settings_vis);
                                let vis_o = Arc::clone(&ipc_overlay_vis);
                                let shown_o = Arc::clone(&ipc_overlay_shown);
                                let fetch_tx = ipc_cmd_tx.clone();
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
                                            let missing = collect_missing_image_hashes(
                                                &guard.entries,
                                                &guard,
                                            );
                                            if !missing.is_empty() {
                                                let _ =
                                                    fetch_tx.send(UiCommand::FetchImages(missing));
                                            }
                                            let visible = apply_ui_snapshot(&ui, &mut guard);
                                            let height = compute_overlay_height(
                                                visible,
                                                !guard.query.is_empty(),
                                            );
                                            show_overlay_window(
                                                &ui,
                                                OVERLAY_WIDTH_PX,
                                                height,
                                                &vis_o,
                                                &shown_o,
                                            );
                                        }
                                        OverlayIpcEvent::Update {
                                            query,
                                            selected_index,
                                            entries,
                                        } => {
                                            guard.query = query;
                                            guard.selected_index = selected_index;
                                            guard.entries = entries;
                                            let missing = collect_missing_image_hashes(
                                                &guard.entries,
                                                &guard,
                                            );
                                            if !missing.is_empty() {
                                                let _ =
                                                    fetch_tx.send(UiCommand::FetchImages(missing));
                                            }
                                            let _ = apply_ui_snapshot(&ui, &mut guard);
                                        }
                                        OverlayIpcEvent::IconLoaded {
                                            hash,
                                            width,
                                            height,
                                            rgba,
                                        } => {
                                            if guard.icons.len() >= 384 {
                                                guard.icons.clear();
                                            }
                                            guard.icons.insert(hash, (width, height, rgba));
                                            if !guard.entries.is_empty() {
                                                let _ = apply_ui_snapshot(&ui, &mut guard);
                                            }
                                        }
                                        OverlayIpcEvent::Hide => {
                                            hide_overlay_window(&ui, &vis_o);
                                        }
                                        OverlayIpcEvent::ShowSettings => {
                                            vis_s.store(true, Ordering::Release);
                                            if let Some(s) = weak_s.upgrade() {
                                                let _ = s.show();
                                                #[cfg(target_os = "windows")]
                                                if let Some(hwnd) =
                                                    win32_overlay::extract_hwnd(s.window())
                                                {
                                                    win32_overlay::bring_window_to_front(hwnd);
                                                }
                                            }
                                            let _ = fetch_tx.send(UiCommand::RefreshSetupState);
                                        }
                                    }
                                });
                            }
                        }
                        Err(err) => {
                            tracing::debug!(%err, "waiting for yestkvm IPC endpoint");
                            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                        }
                    }
                }
            });
        })
        .expect("spawn UI IPC thread");

    overlay.on_cancelled({
        let weak = overlay.as_weak();
        let vis_o = Arc::clone(&overlay_visible);
        move || {
            if let Some(ui) = weak.upgrade() {
                hide_overlay_window(&ui, &vis_o);
            }
        }
    });

    overlay.on_item_activated({
        let weak = overlay.as_weak();
        let cache_ref = Arc::clone(&cache);
        let tx = cmd_tx.clone();
        let vis_o = Arc::clone(&overlay_visible);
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
                hide_overlay_window(&ui, &vis_o);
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

    settings.on_set_option({
        let tx = cmd_tx.clone();
        move |name, value| {
            let _ = tx.send(UiCommand::SetOption(name.into(), value.into()));
            let _ = tx.send(UiCommand::RefreshSetupState);
        }
    });

    settings.on_toggle_cursor_locked({
        let tx = cmd_tx.clone();
        move |locked| {
            let _ = tx.send(UiCommand::SetCursorLocked(locked));
            let _ = tx.send(UiCommand::RefreshSetupState);
        }
    });

    settings.on_toggle_run_as_admin({
        let weak_s = settings.as_weak();
        move |wanted| {
            let saved = elevation::set_run_as_admin_wanted(wanted);
            if let Err(err) = &saved {
                tracing::warn!(%err, "could not save the administrator setting");
            }
            if !wanted || saved.is_err() || elevation::is_elevated() {
                if let Some(s) = weak_s.upgrade() {
                    s.set_run_as_admin(elevation::run_as_admin_wanted());
                }
                return;
            }
            let restart = ["--settings".to_string(), elevation::after_this_process()];
            match elevation::relaunch_elevated(&restart) {
                elevation::Relaunch::Started => {
                    let _ = slint::quit_event_loop();
                }
                outcome => {
                    if let elevation::Relaunch::Failed(err) = &outcome {
                        tracing::warn!(%err, "could not restart as administrator");
                    }
                    let _ = elevation::set_run_as_admin_wanted(false);
                    if let Some(s) = weak_s.upgrade() {
                        s.set_run_as_admin(false);
                    }
                }
            }
        }
    });

    settings.on_toggle_start_with_windows({
        let weak_s = settings.as_weak();
        let cache_ref = Arc::clone(&cache);
        move |on| {
            if let Err(err) = startup::set(on) {
                tracing::warn!(%err, on, "could not change the start with Windows");
                let message = format!("Windows did not save this: {err}");
                set_settings_banner(&weak_s, &cache_ref, message, true);
            }
            if let Some(s) = weak_s.upgrade() {
                s.set_start_with_windows(startup::is_on());
            }
        }
    });

    settings.on_toggle_update_check({
        let updates = updates.clone();
        move |wanted| {
            updates::set_wanted(wanted);
            if wanted {
                updates.check();
            }
        }
    });

    settings.on_check_for_updates({
        let updates = updates.clone();
        move || updates.check()
    });

    settings.on_install_update({
        let updates = updates.clone();
        move || updates.install()
    });

    settings.on_open_page(|page| open_page(&page));

    settings.on_hide_update(|version| updates::hide(&version));

    settings.on_set_mouse_scale({
        let tx = cmd_tx.clone();
        move |dpi_scaling_enabled, sensitivity_pct| {
            let pct = sensitivity_pct.clamp(25, 400) as u16;
            let _ = tx.send(UiCommand::SetMouseScale {
                dpi_scaling_enabled,
                sensitivity_pct: pct,
            });
            let _ = tx.send(UiCommand::RefreshSetupState);
        }
    });

    settings.on_set_mouse_scale_text({
        let tx = cmd_tx.clone();
        let weak_s = settings.as_weak();
        let cache_ref = Arc::clone(&cache);
        move |dpi_scaling_enabled, raw_text| {
            if let Some(pct) = parse_mouse_sensitivity_input(&raw_text) {
                if let Some(s) = weak_s.upgrade() {
                    s.set_mouse_sensitivity_pct(i32::from(pct));
                    s.set_sensitivity_input_text(pct.to_string().into());
                }
                let _ = tx.send(UiCommand::SetMouseScale {
                    dpi_scaling_enabled,
                    sensitivity_pct: pct,
                });
                let _ = tx.send(UiCommand::RefreshSetupState);
            } else {
                set_settings_banner(
                    &weak_s,
                    &cache_ref,
                    "Enter a cursor speed from 25 to 400%.".into(),
                    true,
                );
            }
        }
    });

    settings.on_device_filter_changed({
        let weak_s = settings.as_weak();
        let cache_ref = Arc::clone(&cache);
        move |query| {
            let Some(s) = weak_s.upgrade() else { return };
            let mut guard = cache_ref.lock().expect("ui cache mutex");
            guard.device_filter = query.to_string();
            render_filtered_peer_lists(
                &s,
                &guard.last_discovered,
                &guard.last_paired,
                &guard.device_filter,
            );
        }
    });

    settings.on_toggle_direct_p2p({
        let tx = cmd_tx.clone();
        move |enabled| {
            let _ = tx.send(UiCommand::SetDirectP2p(enabled));
            let _ = tx.send(UiCommand::RefreshSetupState);
        }
    });

    settings.on_scan_direct_link({
        let tx = cmd_tx.clone();
        move || {
            let _ = tx.send(UiCommand::ScanDirectLink);
        }
    });

    settings.on_set_window_streaming({
        let tx = cmd_tx.clone();
        let weak = settings.as_weak();
        move |enabled, drag_to_stream, quality_preset| {
            if let Some(s) = weak.upgrade() {
                show_stream_quality(&s, &quality_preset);
            }
            let _ = tx.send(UiCommand::SetWindowStreaming {
                enabled,
                drag_to_stream,
                quality_preset: quality_preset.to_string(),
            });
            let _ = tx.send(UiCommand::RefreshSetupState);
        }
    });

    settings.on_open_peer_window({
        let tx = cmd_tx.clone();
        move |wid_str| {
            if let Ok(raw) = wid_str.parse::<u64>() {
                let _ = tx.send(UiCommand::OpenPeerWindow(WindowId(raw)));
                let _ = tx.send(UiCommand::RefreshSetupState);
            }
        }
    });

    settings.on_start_window_stream({
        let tx = cmd_tx.clone();
        move |wid_str| {
            if let Ok(raw) = wid_str.parse::<u64>() {
                let _ = tx.send(UiCommand::StartWindowStream(WindowId(raw)));
                let _ = tx.send(UiCommand::RefreshSetupState);
            }
        }
    });

    settings.on_start_display_stream({
        let tx = cmd_tx.clone();
        move |mon_id| {
            let _ = tx.send(UiCommand::StartDisplayStream(mon_id.to_string()));
            let _ = tx.send(UiCommand::RefreshSetupState);
        }
    });

    settings.on_refresh_displays({
        let tx = cmd_tx.clone();
        move || {
            let _ = tx.send(UiCommand::RefreshDisplayOutputs);
            let _ = tx.send(UiCommand::RefreshSetupState);
        }
    });

    settings.on_open_log_folder(open_log_folder);
    settings.on_open_display_settings(|| {
        open_system_display_settings();
    });

    let change_driver = {
        let tx = cmd_tx.clone();
        let weak_s = settings.as_weak();
        let cache_ref = Arc::clone(&cache);
        move |name: &str, install: bool| {
            let (message, started) = {
                let mut guard = cache_ref.lock().expect("ui cache mutex");
                if guard.changing_driver.is_some() {
                    ("One driver is still being installed or removed.", false)
                } else {
                    guard.changing_driver = Some(name.into());
                    let message = if install {
                        "Installing. Approve the administrator prompt."
                    } else {
                        "Uninstalling. Approve the administrator prompt."
                    };
                    (message, true)
                }
            };
            set_settings_banner(&weak_s, &cache_ref, message.into(), false);
            if started {
                let _ = tx.send(UiCommand::ChangeDriver(name.into(), install));
            }
        }
    };
    settings.on_install_vdd({
        let change_driver = change_driver.clone();
        move || change_driver("monitor", true)
    });
    settings.on_change_driver(move |name, install| change_driver(&name, install));

    settings.on_extend_vdd({
        let tx = cmd_tx.clone();
        move || {
            let _ = tx.send(UiCommand::ExtendVdd);
        }
    });

    settings.on_detach_vdd({
        let tx = cmd_tx.clone();
        move || {
            let _ = tx.send(UiCommand::DetachVdd);
        }
    });

    settings.on_stop_window_stream({
        let tx = cmd_tx.clone();
        move |sid_str| {
            if let Ok(sid) = sid_str.parse::<u64>() {
                let _ = tx.send(UiCommand::StopWindowStream(Some(sid)));
                let _ = tx.send(UiCommand::RefreshSetupState);
            }
        }
    });

    settings.on_stop_all_window_streams({
        let tx = cmd_tx.clone();
        move || {
            let _ = tx.send(UiCommand::StopWindowStream(None));
            let _ = tx.send(UiCommand::RefreshSetupState);
        }
    });

    settings.on_connect_peer({
        let tx = cmd_tx.clone();
        let weak_s = settings.as_weak();
        move |endpoint| match validate_connect_endpoint(&endpoint) {
            Ok(clean) => {
                if let Some(s) = weak_s.upgrade() {
                    s.set_connect_error_text("".into());
                }
                let _ = tx.send(UiCommand::ConnectPeer(clean));
                let _ = tx.send(UiCommand::RefreshSetupState);
            }
            Err(msg) => {
                if let Some(s) = weak_s.upgrade() {
                    s.set_connect_error_text(msg.into());
                }
            }
        }
    });

    settings.on_disconnect_peer({
        let tx = cmd_tx.clone();
        move |short_id| {
            let _ = tx.send(UiCommand::DisconnectPeer(short_id.into()));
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

    settings.on_wake_peer({
        let tx = cmd_tx.clone();
        move |peer_hex| {
            let _ = tx.send(UiCommand::WakePeer(peer_hex.to_string()));
        }
    });

    settings.on_set_quick_edge({
        let tx = cmd_tx.clone();
        move |short_id, edge_name| {
            if let Some(edge) = parse_quick_edge(&edge_name) {
                let _ = tx.send(UiCommand::SetQuickEdge(short_id.into(), edge));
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
            let owner = weak_s
                .upgrade()
                .and_then(|s| win32_overlay::extract_hwnd(s.window()));
            #[cfg(target_os = "windows")]
            let copy_res = win32_overlay::copy_text_to_clipboard(owner, &addr);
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
        let cache_ref = Arc::clone(&cache);
        move || {
            open_system_network_settings();
            set_settings_banner(
                &weak_s,
                &cache_ref,
                "Opened Windows Network Settings. Switch profile to Private for LAN pairing."
                    .into(),
                false,
            );
        }
    });

    settings.on_allow_through_firewall({
        let weak_s = settings.as_weak();
        let cache_ref = Arc::clone(&cache);
        move || {
            let (weak_s, cache_ref) = (weak_s.clone(), Arc::clone(&cache_ref));
            std::thread::spawn(move || {
                let result = kvm_drivers::allow_through_firewall();
                show_firewall(&weak_s, false);
                let _ = weak_s.upgrade_in_event_loop(|s| s.set_firewall_busy(false));
                let is_error = result.is_err();
                let message = match result {
                    Ok(()) => "Other PCs can connect to this one on private networks.".into(),
                    Err(err) => err,
                };
                set_settings_banner(&weak_s, &cache_ref, message, is_error);
            });
        }
    });

    settings.on_open_overlay_requested({
        let tx = cmd_tx.clone();
        move || {
            let _ = tx.send(UiCommand::FetchOverlayWindows);
        }
    });

    settings.on_probe_latency({
        let tx = cmd_tx.clone();
        move || {
            let _ = tx.send(UiCommand::ProbeLatency);
            let _ = tx.send(UiCommand::RefreshSetupState);
        }
    });

    settings.on_panic_reclaim({
        let tx = cmd_tx.clone();
        move || {
            let _ = tx.send(UiCommand::PanicReclaim);
            let _ = tx.send(UiCommand::RefreshSetupState);
        }
    });

    settings.on_minimize_to_tray({
        let weak_s = settings.as_weak();
        let vis = Arc::clone(&settings_visible);
        move || {
            vis.store(false, Ordering::Release);
            if let Some(s) = weak_s.upgrade() {
                let _ = s.hide();
            }
        }
    });

    let mut hidden_poll_div: u8 = 0;
    let poll_timer = slint::Timer::default();
    poll_timer.start(
        slint::TimerMode::Repeated,
        std::time::Duration::from_secs(1),
        {
            let tx = cmd_tx.clone();
            let vis = Arc::clone(&settings_visible);
            move || {
                if vis.load(Ordering::Acquire) {
                    hidden_poll_div = 0;
                    let _ = tx.send(UiCommand::RefreshSetupState);
                } else {
                    hidden_poll_div = hidden_poll_div.wrapping_add(1);
                    if hidden_poll_div >= 5 {
                        hidden_poll_div = 0;
                        let _ = tx.send(UiCommand::RefreshSetupState);
                    }
                }
            }
        },
    );

    let tray_timer = slint::Timer::default();
    tray_timer.start(
        slint::TimerMode::Repeated,
        std::time::Duration::from_millis(100),
        {
            let weak_s = settings.as_weak();
            let weak_o = overlay.as_weak();
            let styled_flag = std::rc::Rc::clone(&settings_styled);
            let tx = cmd_tx.clone();
            let vis = Arc::clone(&settings_visible);
            let vis_o = Arc::clone(&overlay_visible);
            let cache_ref = Arc::clone(&cache);
            // For two minutes, because Windows may still be busy with signing in.
            const LOOK_AT_ICON: Duration = Duration::from_secs(3);
            let mut icon_looks = 40;
            let mut next_icon_look = Instant::now() + LOOK_AT_ICON;
            move || {
                #[cfg(target_os = "windows")]
                {
                    if !styled_flag.get()
                        && let Some(s) = weak_s.upgrade()
                        && style_settings_window_chrome(&s)
                    {
                        styled_flag.set(true);
                    }
                    if !vis_o.load(Ordering::Acquire)
                        && let Some(o) = weak_o.upgrade()
                        && let Some(hwnd) = win32_overlay::extract_hwnd(o.window())
                    {
                        win32_overlay::ensure_overlay_excluded_from_taskbar(hwnd);
                    }
                }
                #[cfg(not(target_os = "windows"))]
                let _ = (&weak_o, &styled_flag, &vis_o);
                let Some(handle) = &tray_handle else {
                    return;
                };
                if icon_looks > 0 && Instant::now() >= next_icon_look {
                    icon_looks -= 1;
                    next_icon_look += LOOK_AT_ICON;
                    handle.bring_back();
                }
                if let Ok(guard) = cache_ref.lock() {
                    handle.set_status(guard.desired_tray.0, &guard.desired_tray.1);
                    handle.sync_checks(
                        guard.desired_checks.0,
                        guard.desired_checks.1,
                        guard.desired_checks.2,
                        guard.desired_checks.3,
                    );
                    handle.sync_p2p(guard.desired_p2p.0, guard.desired_p2p.1);
                }
                if let Some(news) = updates.news() {
                    handle.offer_update(&news.version, news.is_new);
                }
                while let Some(action) = handle.poll_action() {
                    match action {
                        TrayAction::Update => {
                            vis.store(true, Ordering::Release);
                            let _ = tx.send(UiCommand::RefreshSetupState);
                            if let Some(s) = weak_s.upgrade() {
                                if s.get_update().version.is_empty() {
                                    updates.check();
                                }
                                s.set_update_hidden(false);
                                s.invoke_scroll_to_top();
                                let _ = s.show();
                                #[cfg(target_os = "windows")]
                                if let Some(hwnd) = win32_overlay::extract_hwnd(s.window()) {
                                    win32_overlay::bring_window_to_front(hwnd);
                                }
                            }
                        }
                        TrayAction::ToggleWindow => {
                            let currently_vis = vis.load(Ordering::Acquire);
                            if currently_vis {
                                vis.store(false, Ordering::Release);
                                if let Some(s) = weak_s.upgrade() {
                                    let _ = s.hide();
                                }
                            } else {
                                vis.store(true, Ordering::Release);
                                let _ = tx.send(UiCommand::RefreshSetupState);
                                if let Some(s) = weak_s.upgrade() {
                                    let _ = s.show();
                                    #[cfg(target_os = "windows")]
                                    if let Some(hwnd) = win32_overlay::extract_hwnd(s.window()) {
                                        win32_overlay::bring_window_to_front(hwnd);
                                    }
                                }
                            }
                        }
                        TrayAction::OpenSettings => {
                            vis.store(true, Ordering::Release);
                            let _ = tx.send(UiCommand::RefreshSetupState);
                            if let Some(s) = weak_s.upgrade() {
                                s.set_active_tab(0);
                                let _ = s.show();
                                #[cfg(target_os = "windows")]
                                if let Some(hwnd) = win32_overlay::extract_hwnd(s.window()) {
                                    win32_overlay::bring_window_to_front(hwnd);
                                }
                            }
                        }
                        TrayAction::OpenDiagnostics => {
                            vis.store(true, Ordering::Release);
                            let _ = tx.send(UiCommand::RefreshSetupState);
                            if let Some(s) = weak_s.upgrade() {
                                s.set_active_tab(3);
                                let _ = s.show();
                                #[cfg(target_os = "windows")]
                                if let Some(hwnd) = win32_overlay::extract_hwnd(s.window()) {
                                    win32_overlay::bring_window_to_front(hwnd);
                                }
                            }
                        }
                        TrayAction::ShowOverlay => {
                            let _ = tx.send(UiCommand::FetchOverlayWindows);
                        }
                        TrayAction::SetUnifiedAltTab(enabled) => {
                            if let Ok(mut guard) = cache_ref.lock() {
                                guard.desired_checks.0 = enabled;
                            }
                            let _ = tx.send(UiCommand::SetUnifiedAltTab(enabled));
                            let _ = tx.send(UiCommand::RefreshSetupState);
                        }
                        TrayAction::SetClipboard(enabled) => {
                            if let Ok(mut guard) = cache_ref.lock() {
                                guard.desired_checks.1 = enabled;
                            }
                            let _ = tx.send(UiCommand::SetClipboardEnabled(enabled));
                        }
                        TrayAction::SetAutoDpi(enabled) => {
                            let sensitivity_pct = {
                                let mut guard = cache_ref.lock().expect("ui cache mutex");
                                guard.desired_checks.2 = enabled;
                                guard
                                    .latest_setup
                                    .as_ref()
                                    .map_or(100, |s| s.mouse_sensitivity_pct)
                            };
                            let _ = tx.send(UiCommand::SetMouseScale {
                                dpi_scaling_enabled: enabled,
                                sensitivity_pct,
                            });
                            let _ = tx.send(UiCommand::RefreshSetupState);
                        }
                        TrayAction::SetCursorLocked(locked) => {
                            if let Ok(mut guard) = cache_ref.lock() {
                                guard.desired_checks.3 = locked;
                            }
                            let _ = tx.send(UiCommand::SetCursorLocked(locked));
                            let _ = tx.send(UiCommand::RefreshSetupState);
                        }
                        TrayAction::SetDirectP2p(enabled) => {
                            if let Ok(mut guard) = cache_ref.lock() {
                                guard.desired_p2p.1 = enabled;
                            }
                            let _ = tx.send(UiCommand::SetDirectP2p(enabled));
                            let _ = tx.send(UiCommand::RefreshSetupState);
                        }
                        TrayAction::Quit => {
                            let _ = slint::quit_event_loop();
                        }
                    }
                }
            }
        },
    );

    let show = {
        let weak_s = settings.as_weak();
        let vis = Arc::clone(&settings_visible);
        let tx = cmd_tx.clone();
        move || {
            let (vis, tx) = (Arc::clone(&vis), tx.clone());
            let _ = weak_s.upgrade_in_event_loop(move |s| {
                vis.store(true, Ordering::Release);
                let _ = tx.send(UiCommand::RefreshSetupState);
                let _ = s.show();
                #[cfg(target_os = "windows")]
                if let Some(hwnd) = win32_overlay::extract_hwnd(s.window()) {
                    win32_overlay::bring_window_to_front(hwnd);
                }
            });
        }
    };
    running.listen(show, || {
        tracing::info!("the installer asked to quit");
        let _ = slint::quit_event_loop();
    });
    slint::run_event_loop_until_quit().expect("run Slint event loop");
    Running::closing();
    drop(tray_timer);
    drop(poll_timer);
    if let Some(mut daemon) = isolated_daemon.take() {
        daemon.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_core::{PeerId, WindowId};

    #[test]
    fn an_error_is_shown_once_and_goes_away_with_its_cause() {
        let failed = Some("No answer");
        let show = Some(NextNotice::Error("No answer"));
        assert_eq!(next_notice("", None, failed, false), show);
        assert_eq!(next_notice("No answer", failed, failed, false), None);
        // Closed by the user.
        assert_eq!(next_notice("", failed, failed, false), None);
        assert_eq!(next_notice("", Some("Other"), failed, false), show);
        // Connected after all.
        let gone = Some(NextNotice::Nothing);
        assert_eq!(next_notice("No answer", failed, None, false), gone);
        assert_eq!(next_notice("Saved.", failed, None, false), None);
        // A short message also ends while there still is an error.
        assert_eq!(next_notice("Saved.", failed, failed, true), gone);
        assert_eq!(next_notice("Saved.", None, None, false), None);
    }

    #[test]
    fn maps_window_info_to_slint_entry() {
        let info = WindowInfo {
            peer_id: PeerId::from_bytes([2u8; 32]),
            peer_name: "Laptop".into(),
            window_id: WindowId(42),
            app_name: "Terminal".into(),
            title: "cargo test".into(),
            icon_hash: None,
            thumbnail_hash: None,
            is_elevated: true,
            last_active_ms: 99,
        };
        let entry = info_to_window_entry(&info);
        assert_eq!(entry.app_name, "Terminal");
        assert_eq!(entry.peer_name, "Laptop");
        assert!(entry.uipi_protected);
        assert!(!entry.has_icon);
        assert!(!entry.has_preview);
        assert!(!DEFAULT_IPC_ENDPOINT.is_empty());
    }

    #[test]
    fn item_with_cached_icon_populates_slint_image() {
        let hash = [9u8; 32];
        let thumb_hash = [7u8; 32];
        let mut icons = HashMap::new();
        icons.insert(hash, (2, 2, vec![255u8; 2 * 2 * 4]));
        icons.insert(thumb_hash, (4, 3, vec![128u8; 4 * 3 * 4]));
        let item = OverlayWindowItem {
            peer_id: PeerId::from_bytes([1u8; 32]),
            peer_name: "PC-1".into(),
            window_id: WindowId(7),
            app_name: "Code".into(),
            title: "lib.rs".into(),
            icon_hash: Some(hash),
            thumbnail_hash: Some(thumb_hash),
            is_elevated: false,
            streamed_from: None,
        };
        let entry = item_to_window_entry(&item, &icons, Some(PeerId::from_bytes([1u8; 32])));
        assert!(entry.has_icon);
        assert!(entry.has_preview);
        assert!(entry.is_local);
        assert_eq!(entry.initial, "C");
        assert_eq!(entry.icon.size().width, 2);
        assert_eq!(entry.icon.size().height, 2);
        assert_eq!(entry.preview.size().width, 4);
        assert_eq!(entry.preview.size().height, 3);
    }

    #[test]
    fn presets_show_the_values_they_stream_at() {
        assert_eq!(quality_fields("lite"), ("lite".into(), 720, 30, 6));
        assert_eq!(quality_fields("balanced"), ("balanced".into(), 0, 60, 12));
        assert_eq!(quality_fields("game"), ("game".into(), 1440, 60, 20));
        assert_eq!(
            quality_fields("custom native 120fps 50mbps"),
            ("custom".into(), 0, 120, 50)
        );
    }

    #[test]
    fn app_initial_takes_the_first_letter() {
        assert_eq!(app_initial("  vs code"), "V");
        assert_eq!(app_initial("---"), "W");
    }

    #[test]
    fn switcher_grid_grows_then_scrolls_instead_of_shrinking() {
        let big = overlay_grid(8);
        assert_eq!((big.columns, big.card_w, big.visible_rows), (4, 214, 2));
        let three = overlay_grid(3);
        assert_eq!((three.rows, three.visible_rows), (1, 1));

        let medium = overlay_grid(14);
        assert_eq!(
            (medium.columns, medium.rows, medium.visible_rows),
            (5, 3, 3)
        );
        assert!(medium.card_w < big.card_w);
        assert_eq!(overlay_grid(15).rows, 3);

        let many = overlay_grid(40);
        assert_eq!(many.card_w, medium.card_w, "cards do not shrink past 15");
        assert_eq!((many.rows, many.visible_rows), (8, 3));

        // Never wider than the overlay, with the scrollbar when the list scrolls.
        for count in [1, 8, 9, 40] {
            let g = overlay_grid(count);
            let grid_w = g.columns as i32 * (g.card_w + OVERLAY_GAP) - OVERLAY_GAP;
            let scrollbar = if g.rows > g.visible_rows { 12 } else { 0 };
            assert!(grid_w + 32 + scrollbar <= OVERLAY_WIDTH_PX, "{count}");
        }
        assert_eq!(
            compute_overlay_height(40, false),
            compute_overlay_height(15, false)
        );
        assert!(compute_overlay_height(15, true) > compute_overlay_height(15, false));
    }

    fn window_on(peer: PeerId, id: u64, app: &str, title: &str) -> WindowInfo {
        WindowInfo {
            peer_id: peer,
            peer_name: String::new(),
            window_id: WindowId(id),
            app_name: app.into(),
            title: title.into(),
            icon_hash: None,
            thumbnail_hash: None,
            is_elevated: false,
            last_active_ms: 0,
        }
    }

    #[test]
    fn streaming_list_separates_the_apps_of_both_pcs() {
        let local = PeerId::from_bytes([1u8; 32]);
        let remote = PeerId::from_bytes([2u8; 32]);
        let windows = || {
            vec![
                window_on(local, 1, "Orca", "Orca"),
                window_on(remote, 2, "chrome", "News"),
                window_on(remote, 3, "yestkvm", "Yest KVM"),
                window_on(remote, 4, "Code", "main.rs"),
            ]
        };
        let ids = |rows: &[LocalWindowRow]| -> Vec<String> {
            rows.iter().map(|r| r.window_id_str.to_string()).collect()
        };
        let (here, there) = streamable_windows(local, None, &[], windows());
        assert_eq!((ids(&here), ids(&there)), (vec!["1".into()], vec![]));

        let (_, there) = streamable_windows(local, Some(remote), &[], windows());
        assert_eq!(ids(&there), ["2", "4"]);

        // `main.rs` runs here and is only shown there.
        let sent = [kvm_ipc::ActiveStreamIpcItem {
            stream_id: 9,
            window_id: WindowId(8),
            title: "main.rs".into(),
            app_name: "Code".into(),
            outbound: true,
            width: 0,
            height: 0,
            fps: 0,
            codec_name: String::new(),
            game_mouse_locked: false,
            is_display: false,
        }];
        let (_, there) = streamable_windows(local, Some(remote), &sent, windows());
        assert_eq!(ids(&there), ["2"]);
    }

    /// Renders the streaming list to `target/streaming-list.png` for a look.
    #[test]
    #[ignore = "writes an image; run alone: cargo test -p kvm-ui -- --ignored render_streaming_list"]
    fn render_streaming_list_preview() {
        let window = offscreen_window();
        let ui = SettingsWindow::new().unwrap();
        let rows = |names: &[(&str, &str)]| {
            let rows: Vec<_> = names
                .iter()
                .map(|(app, title)| LocalWindowRow {
                    window_id_str: "1".into(),
                    app_name: (*app).into(),
                    title: (*title).into(),
                })
                .collect();
            ModelRc::from(Rc::new(VecModel::from(rows)))
        };
        ui.set_window_streaming_enabled(true);
        ui.set_has_connected_peer(true);
        ui.set_connected_peer_name("BIL-TUF".into());
        ui.set_display_outputs(ModelRc::from(Rc::new(VecModel::from(vec![
            DisplayOutputRow {
                title: "Primary Display".into(),
                detail: "1920x1080 60 Hz".into(),
                is_primary: true,
                ..Default::default()
            },
        ]))));
        ui.set_peer_stream_windows(rows(&[
            ("chrome", "Inbox - Google Chrome"),
            ("Code", "main.rs - Visual Studio Code"),
            ("explorer", "Documents - File Explorer"),
        ]));
        ui.set_local_stream_windows(rows(&[("Orca", "Orca"), ("ms-teams", "Chat | Teams")]));
        ui.show().unwrap();
        write_window_png(&window, 980, 1100, "streaming-list");
    }

    /// Renders the first page with several PCs to `target/connections-*.png` for a look.
    #[test]
    #[ignore = "writes images; run alone: cargo test -p kvm-ui -- --ignored render_connections"]
    fn render_connections_preview() {
        let window = offscreen_window();
        let ui = SettingsWindow::new().unwrap();
        let row = |name: &str, edge: &str, main| ConnectedPeerRow {
            name: name.into(),
            peer_hex: "3f9a01c2".into(),
            edge: edge.into(),
            main,
            problem: "".into(),
        };
        let show = |rows: Vec<ConnectedPeerRow>, name| {
            ui.set_has_connected_peer(!rows.is_empty());
            ui.set_connected_peers(ModelRc::from(Rc::new(VecModel::from(rows))));
            ui.show().unwrap();
            write_window_png(&window, 980, 760, name);
        };
        ui.set_diag_rtt_text("0.8 ms".into());
        ui.set_discovered_peers(ModelRc::from(Rc::new(VecModel::from(vec![
            DiscoveredPeerRow {
                name: "OFFICE".into(),
                endpoint: "192.168.1.20:24800".into(),
            },
        ]))));
        let sleeping = |name: &str, ready| SleepingPeerRow {
            name: name.into(),
            peer_hex: "3f9a01c2".into(),
            detail: wake_detail(ready).into(),
        };
        let asleep = vec![sleeping("SERVER", true), sleeping("NOTEBOOK", false)];
        ui.set_sleeping_peers(ModelRc::from(Rc::new(VecModel::from(asleep))));
        show(Vec::new(), "connections-none");
        show(vec![row("DESKTOP", "Right", true)], "connections-one");
        show(
            vec![
                row("DESKTOP", "Right", true),
                ConnectedPeerRow {
                    problem: problem_label(PeerProblem::Blocked).into(),
                    ..row("LAPTOP", "Left", false)
                },
                ConnectedPeerRow {
                    problem: problem_label(PeerProblem::Silent).into(),
                    ..row("MINI-PC", "Top", false)
                },
            ],
            "connections-three",
        );
    }

    /// Renders the window at each step of pairing to `target/pairing-*.png`. The video in the
    /// README uses them.
    #[test]
    #[ignore = "writes images; run alone: cargo test -p kvm-ui -- --ignored render_pairing_for_video"]
    fn render_pairing_for_video() {
        let window = offscreen_window();
        slint::platform::WindowAdapter::window(&*window)
            .dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged { scale_factor: 2.0 });
        let ui = SettingsWindow::new().unwrap();
        ui.set_version_text("v1.0.0".into());
        ui.set_status_text("Ready".into());
        ui.set_network_profile("Private".into());
        ui.set_diag_rtt_text("0.8 ms".into());
        let (w, h, logo) = tray::load_brand_logo_light_rgba();
        ui.set_brand_logo(Image::from_rgba8(
            SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&logo, w, h),
        ));
        ui.set_pending_tofu_code("482-910".into());
        for (pc, name, other, address, title) in [
            (
                "desktop",
                "DESKTOP",
                "LAPTOP",
                "192.168.1.20",
                "Pairing with 192.168.1.21:24800",
            ),
            (
                "laptop",
                "LAPTOP",
                "DESKTOP",
                "192.168.1.21",
                "PC 3f9a01c2 wants to pair with this PC",
            ),
        ] {
            ui.set_peer_name(name.into());
            ui.set_local_ip_text(address.into());
            ui.set_pending_pairing_title(title.into());
            for step in ["found", "code", "waiting", "connected"] {
                let connected = step == "connected";
                ui.set_has_pending_pairing(matches!(step, "code" | "waiting"));
                ui.set_pending_pairing_confirmed(step == "waiting");
                ui.set_has_connected_peer(connected);
                let found = DiscoveredPeerRow {
                    name: other.into(),
                    endpoint: if pc == "desktop" {
                        "192.168.1.21:24800".into()
                    } else {
                        "192.168.1.20:24800".into()
                    },
                };
                let peer = ConnectedPeerRow {
                    name: other.into(),
                    peer_hex: "3f9a01c2".into(),
                    edge: if pc == "desktop" { "Right" } else { "Left" }.into(),
                    main: true,
                    problem: "".into(),
                };
                let found: Vec<_> = (!connected).then_some(found).into_iter().collect();
                let peers: Vec<_> = connected.then_some(peer).into_iter().collect();
                ui.set_discovered_peers(ModelRc::from(Rc::new(VecModel::from(found))));
                ui.set_connected_peers(ModelRc::from(Rc::new(VecModel::from(peers))));
                ui.show().unwrap();
                write_window_png(&window, 1480, 960, &format!("pairing-{pc}-{step}"));
            }
        }
    }

    /// Renders the settings page to `target/settings-*.png` for a look.
    #[test]
    #[ignore = "writes images; run alone: cargo test -p kvm-ui -- --ignored render_settings"]
    fn render_settings_preview() {
        let window = offscreen_window();
        let ui = SettingsWindow::new().unwrap();
        ui.set_active_tab(2);
        ui.set_switch_hotkey("Ctrl+Alt+S".into());
        ui.set_clipboard_images(false);
        ui.set_microphone_driver(driver_row("microphone"));
        ui.set_gamepad_driver(DriverRow {
            busy: true,
            ..driver_row("gamepad")
        });
        ui.set_monitor_driver(driver_row("monitor"));
        ui.set_window_streaming_enabled(true);
        ui.set_screen_scale(150);
        ui.set_network_profile("Private".into());
        ui.set_firewall_blocked(true);
        let peer = |name: &str, microphone, gamepad| ConnectedPeer {
            peer_id: PeerId::from_bytes([1; 32]),
            display_name: name.into(),
            edge: None,
            main: true,
            controlled: false,
            drivers: Some(kvm_core::DeviceDrivers {
                microphone,
                gamepad,
            }),
            problem: None,
        };
        let peers = [peer("LAPTOP", true, false), peer("OFFICE", false, false)];
        let local = kvm_ipc::LocalDevices {
            microphone: kvm_ipc::LocalMicrophone::Found("Headset (USB Audio)".into()),
            ..Default::default()
        };
        let microphone = Sharing::of_microphone(&local, &peers);
        ui.set_microphone_possible(microphone.possible);
        ui.set_microphone_checks(check_rows(&microphone));
        ui.set_gamepad_checks(check_rows(&Sharing::of_gamepads(&local, &peers)));
        ui.show().unwrap();
        write_window_png(&window, 980, 2200, "settings-wide");
        ui.set_run_as_admin(true);
        ui.set_start_with_windows(true);
        ui.set_has_connected_peer(true);
        ui.set_p2p_local_supported(true);
        ui.set_p2p_remote_supported(true);
        ui.set_p2p_connecting(true);
        ui.set_p2p_enabled(true);
        ui.set_p2p_status_text(
            "Try 1 of 3. The connection you have stays until the new one works.".into(),
        );
        write_window_png(&window, 740, 2200, "settings-narrow");
    }

    /// Renders a long, a short and a good notice to `target/notice-*.png` for a look.
    #[test]
    #[ignore = "writes images; run alone: cargo test -p kvm-ui -- --ignored render_notice"]
    fn render_notice_preview() {
        let window = offscreen_window();
        let ui = SettingsWindow::new().unwrap();
        ui.show().unwrap();
        for (name, text, is_error) in [
            (
                "long",
                "No answer from 192.168.1.50:24800. Check that Yest KVM is running on that PC, that both PCs are on \
                 the same network and that the firewall there allows it.",
                true,
            ),
            ("short", "Already connected to that PC.", true),
            ("good", "Saved.", false),
        ] {
            ui.set_banner_message(text.into());
            ui.set_banner_is_error(is_error);
            write_window_png(&window, 740, 400, &format!("notice-{name}"));
        }

        // The X closes it.
        let position = slint::LogicalPosition::new(740.0 - 36.0, 0.0);
        let click = |y: f32| {
            use slint::platform::{PointerEventButton, WindowEvent};
            let position = slint::LogicalPosition { y, ..position };
            let button = PointerEventButton::Left;
            let window = ui.window();
            window.dispatch_event(WindowEvent::PointerMoved { position });
            window.dispatch_event(WindowEvent::PointerPressed { position, button });
            window.dispatch_event(WindowEvent::PointerReleased { position, button });
        };
        let closed_at = (40..200).find(|y| {
            click(*y as f32);
            ui.get_banner_message().is_empty()
        });
        println!("closed at y={closed_at:?}");
        assert!(closed_at.is_some());
    }

    /// Renders the notice about a newer version to `target/update-*.png` for a look and clicks on
    /// it.
    #[test]
    #[ignore = "writes images; run alone: cargo test -p kvm-ui -- --ignored render_update"]
    fn render_update_preview() {
        let window = offscreen_window();
        let ui = SettingsWindow::new().unwrap();
        ui.set_network_profile("Private".into());
        ui.show().unwrap();
        let state = |step: &str, percent, error: &str| UpdateState {
            version: "1.1.0".into(),
            current: "1.0.1".into(),
            page: "https://example.com/1.1.0".into(),
            step: step.into(),
            percent,
            error: error.into(),
        };
        let failed = "The server name or address could not be resolved";
        for (name, update, installs) in [
            ("available", state("", 0, ""), true),
            ("portable", state("", 0, ""), false),
            ("downloading", state("downloading", 42, ""), true),
            ("installing", state("installing", 100, ""), true),
            ("failed", state("", 0, failed), true),
        ] {
            ui.set_update(update);
            ui.set_update_installs(installs);
            write_window_png(&window, 740, 300, &format!("update-{name}"));
        }
        ui.set_active_tab(2);
        write_window_png(&window, 980, 2300, "update-settings");
        ui.set_active_tab(0);

        // What a click on every spot of the strip does, from the right.
        let clicked = Rc::new(std::cell::RefCell::new(Vec::new()));
        let note = |what: &str| {
            let (clicked, what) = (Rc::clone(&clicked), what.to_string());
            move || {
                let mut clicked = clicked.borrow_mut();
                if clicked.last() != Some(&what) {
                    clicked.push(what.clone());
                }
            }
        };
        ui.on_install_update(note("install"));
        ui.on_open_page({
            let note = note("page");
            move |page| {
                assert_eq!(page, "https://example.com/1.1.0");
                note();
            }
        });
        ui.on_hide_update({
            let note = note("close");
            move |version| {
                assert_eq!(version, "1.1.0");
                note();
            }
        });
        let sweep = |update: UpdateState, installs| {
            use slint::platform::{PointerEventButton, WindowEvent};
            ui.set_update(update);
            ui.set_update_installs(installs);
            write_window_png(&window, 740, 300, "update-clicked");
            clicked.borrow_mut().clear();
            for x in (300..720).rev().step_by(4) {
                ui.set_update_hidden(false);
                let position = slint::LogicalPosition::new(x as f32, 122.0);
                let button = PointerEventButton::Left;
                let window = ui.window();
                window.dispatch_event(WindowEvent::PointerMoved { position });
                window.dispatch_event(WindowEvent::PointerPressed { position, button });
                window.dispatch_event(WindowEvent::PointerReleased { position, button });
            }
            clicked.borrow().clone()
        };
        assert_eq!(sweep(state("", 0, ""), true), ["close", "install", "page"]);
        assert_eq!(sweep(state("", 0, ""), false), ["close", "page"]);
        assert!(sweep(state("downloading", 42, ""), true).is_empty());
    }

    /// Renders the Diagnostics page to `target/diagnostics-*.png` for a look.
    #[test]
    #[ignore = "writes images; run alone: cargo test -p kvm-ui -- --ignored render_diagnostics"]
    fn render_diagnostics_preview() {
        let window = offscreen_window();
        let ui = SettingsWindow::new().unwrap();
        ui.set_active_tab(3);
        ui.show().unwrap();
        write_window_png(&window, 980, 760, "diagnostics-wide");
        write_window_png(&window, 740, 760, "diagnostics-narrow");
    }

    fn offscreen_window() -> Rc<slint::platform::software_renderer::MinimalSoftwareWindow> {
        use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
        struct Offscreen(Rc<MinimalSoftwareWindow>);
        impl slint::platform::Platform for Offscreen {
            fn create_window_adapter(
                &self,
            ) -> Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
                Ok(self.0.clone())
            }
        }
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(Offscreen(window.clone()))).unwrap();
        window
    }

    /// Draws `window` at `w` x `h` into `target/<name>.png`.
    fn write_window_png(
        window: &slint::platform::software_renderer::MinimalSoftwareWindow,
        w: usize,
        h: usize,
        name: &str,
    ) {
        use slint::platform::software_renderer::PremultipliedRgbaColor;
        window.set_size(slint::PhysicalSize::new(w as u32, h as u32));
        window.request_redraw();
        let mut pixels = vec![PremultipliedRgbaColor::default(); w * h];
        window.draw_if_needed(|renderer| {
            renderer.render(&mut pixels, w);
        });
        let path = format!("{}/../../target/{name}.png", env!("CARGO_MANIFEST_DIR"));
        let file = std::fs::File::create(&path).unwrap();
        let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), w as u32, h as u32);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let rgba: Vec<u8> = pixels
            .iter()
            .flat_map(|p| [p.red, p.green, p.blue, 255])
            .collect();
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&rgba)
            .unwrap();
    }

    /// Renders the switcher with 6, 14 and 40 windows to `target/switcher-*.png` for a look.
    #[test]
    #[ignore = "writes images; run alone: cargo test -p kvm-ui -- --ignored render_switcher"]
    fn render_switcher_preview() {
        let window = offscreen_window();
        let ui = UnifiedOverlay::new().unwrap();
        let local = PeerId::from_bytes([1u8; 32]);
        let remote = PeerId::from_bytes([2u8; 32]);
        let apps = [
            "Orca",
            "Notepad",
            "File Explorer",
            "Chrome",
            "Teams",
            "Code",
            "Slack",
        ];
        for (count, selected) in [(6, 1), (14, 7), (40, 22)] {
            let mut cache = UiCache {
                local_peer_id: Some(local),
                selected_index: selected,
                ..UiCache::default()
            };
            cache.entries = (0..count)
                .map(|i| OverlayWindowItem {
                    peer_id: if i % 3 == 2 { remote } else { local },
                    peer_name: "BIL-TUF".into(),
                    window_id: WindowId(i as u64),
                    app_name: apps[i % apps.len()].into(),
                    title: format!("{} window {i}", apps[i % apps.len()]),
                    icon_hash: None,
                    thumbnail_hash: None,
                    is_elevated: false,
                    streamed_from: (i == 1).then(|| "BIL-TUF".into()),
                })
                .collect();
            let shown = apply_ui_snapshot(&ui, &mut cache);
            let (w, h) = (
                OVERLAY_WIDTH_PX as usize,
                compute_overlay_height(shown, false) as usize,
            );
            ui.show().unwrap();
            write_window_png(&window, w, h, &format!("switcher-{count}"));
        }
    }

    /// Renders the switcher for the video in the README to `target/switcher-{a,b}-*.png`. The
    /// windows in it are pictures from the video, see `docs/media/src/render.mjs`.
    #[test]
    #[ignore = "writes images; run alone: cargo test -p kvm-ui -- --ignored render_switcher_for_video"]
    fn render_switcher_for_video() {
        let window = offscreen_window();
        slint::platform::WindowAdapter::window(&*window)
            .dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged { scale_factor: 2.0 });
        let ui = UnifiedOverlay::new().unwrap();
        let local = PeerId::from_bytes([1u8; 32]);
        let laptop = PeerId::from_bytes([2u8; 32]);
        let mut cache = UiCache {
            local_peer_id: Some(local),
            ..UiCache::default()
        };
        let mut entry = |id: u8, peer_id, title: &str, picture: &str, color: [u8; 4]| {
            let path = format!(
                "{}/../../target/window-{picture}.png",
                env!("CARGO_MANIFEST_DIR")
            );
            let file = std::io::BufReader::new(std::fs::File::open(path).unwrap());
            let mut reader = png::Decoder::new(file).read_info().unwrap();
            let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
            let info = reader.next_frame(&mut pixels).unwrap();
            let rgba = match info.color_type {
                png::ColorType::Rgba => pixels,
                _ => pixels
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .flat_map(|[r, g, b]| [*r, *g, *b, 255])
                    .collect(),
            };
            let (icon, thumbnail) = ([id; 32], [id + 100; 32]);
            cache.icons.insert(icon, (32, 32, color.repeat(32 * 32)));
            cache
                .icons
                .insert(thumbnail, (info.width, info.height, rgba));
            OverlayWindowItem {
                peer_id,
                peer_name: "LAPTOP".into(),
                window_id: WindowId(u64::from(id)),
                app_name: title.into(),
                title: title.into(),
                icon_hash: Some(icon),
                thumbnail_hash: Some(thumbnail),
                is_elevated: false,
                streamed_from: None,
            }
        };
        let chat = entry(1, laptop, "Message to Sam", "chat", [0x2f, 0x8f, 0x5b, 255]);
        let report = entry(2, local, "Report", "report", [0x5b, 0x63, 0xc7, 255]);
        let call = entry(3, laptop, "Team call", "call", [0xc0, 0x55, 0x2b, 255]);
        let notes = entry(4, local, "Notes", "notes", [0xe0, 0xa6, 0x30, 255]);
        let first = [chat, report, call, notes];
        let mut second = first.clone();
        second.rotate_right(1);
        for (name, entries, selections) in [("a", first, 1..=3), ("b", second, 1..=1)] {
            cache.entries = entries.to_vec();
            for selected in selections {
                cache.selected_index = selected;
                let shown = apply_ui_snapshot(&ui, &mut cache);
                let (w, h) = (OVERLAY_WIDTH_PX, compute_overlay_height(shown, false));
                ui.show().unwrap();
                write_window_png(
                    &window,
                    w as usize * 2,
                    h as usize * 2,
                    &format!("switcher-{name}-{selected}"),
                );
            }
        }
    }

    #[test]
    fn switcher_scrolls_just_enough_to_show_the_selection() {
        let g = overlay_grid(40);
        assert_eq!(overlay_top_row(0, &g, 0), 0);
        assert_eq!(overlay_top_row(14, &g, 0), 0, "row 2 is still on screen");
        assert_eq!(overlay_top_row(15, &g, 0), 1, "row 3 scrolls one row");
        assert_eq!(overlay_top_row(39, &g, 0), 5, "last row at the bottom");
        assert_eq!(
            overlay_top_row(2, &g, 5),
            0,
            "back to the top after wrapping"
        );
        assert_eq!(overlay_top_row(30, &g, 4), 4, "already visible");
        assert_eq!(overlay_top_row(3, &overlay_grid(8), 3), 0);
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
    fn parse_mouse_sensitivity_input_handles_percent_and_clamping() {
        assert_eq!(parse_mouse_sensitivity_input("150"), Some(150));
        assert_eq!(parse_mouse_sensitivity_input(" 150 % "), Some(150));
        assert_eq!(parse_mouse_sensitivity_input("250"), Some(250));
        assert_eq!(parse_mouse_sensitivity_input("10"), Some(25));
        assert_eq!(parse_mouse_sensitivity_input("999"), Some(400));
        assert_eq!(parse_mouse_sensitivity_input("0"), None);
        assert_eq!(parse_mouse_sensitivity_input(""), None);
        assert_eq!(parse_mouse_sensitivity_input("fast"), None);
    }

    #[test]
    fn device_filter_matches_case_insensitively() {
        assert!(matches_device_filter(
            "",
            &["USER-PC", "192.168.0.137:24800"]
        ));
        assert!(matches_device_filter(
            "user",
            &["USER-PC", "192.168.0.137:24800"]
        ));
        assert!(matches_device_filter(
            "0.137",
            &["USER-PC", "192.168.0.137:24800"]
        ));
        assert!(!matches_device_filter(
            "laptop",
            &["USER-PC", "192.168.0.137:24800"]
        ));
    }

    #[test]
    fn validate_connect_endpoint_rejects_empty_and_whitespace() {
        assert_eq!(
            validate_connect_endpoint(" 192.168.0.137 "),
            Ok("192.168.0.137".into())
        );
        assert_eq!(
            validate_connect_endpoint("192.168.0.137:24800"),
            Ok("192.168.0.137:24800".into())
        );
        assert!(validate_connect_endpoint("   ").is_err());
        assert!(validate_connect_endpoint("192.168.0.137 24800").is_err());
    }

    #[test]
    fn format_local_address_badge_includes_name_ips_and_port() {
        let formatted = format_local_address_badge("DESKTOP-A", &["192.168.1.42".into()], 24800);
        assert_eq!(formatted, "DESKTOP-A • 192.168.1.42:24800");
        let fallback = format_local_address_badge("LAPTOP", &[], 24800);
        assert_eq!(fallback, "LAPTOP • 127.0.0.1:24800");
    }

    #[test]
    fn classify_launch_mode_handles_all_modes() {
        assert_eq!(
            classify_launch_mode(&[]),
            LaunchMode::Gui {
                start_minimized: false
            }
        );
        assert_eq!(
            classify_launch_mode(&["--tray".into()]),
            LaunchMode::Gui {
                start_minimized: true
            }
        );
        assert_eq!(
            classify_launch_mode(&["--minimized".into()]),
            LaunchMode::Gui {
                start_minimized: true
            }
        );
        assert_eq!(
            classify_launch_mode(&["--settings".into()]),
            LaunchMode::Gui {
                start_minimized: false
            }
        );
        assert_eq!(
            classify_launch_mode(&["--updated".into()]),
            LaunchMode::Gui {
                start_minimized: false
            }
        );
        assert_eq!(
            classify_launch_mode(&["--daemon".into(), "--listen".into(), "25000".into()]),
            LaunchMode::Daemon(vec!["--listen".into(), "25000".into()])
        );
        assert_eq!(
            classify_launch_mode(&["status".into()]),
            LaunchMode::Cli(vec!["status".into()])
        );
        assert_eq!(
            classify_launch_mode(&["--help".into()]),
            LaunchMode::Cli(vec!["--help".into()])
        );
        assert_eq!(
            classify_launch_mode(&["--version".into()]),
            LaunchMode::Version
        );
        assert_eq!(classify_launch_mode(&["--check".into()]), LaunchMode::Check);
    }
}
