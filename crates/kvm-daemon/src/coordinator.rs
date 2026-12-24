use crate::clipboard::{ClipboardProvider, ClipboardSyncEngine, MockClipboardProvider};
use crate::clipboard_files::{FileFetcher, FileServer, MIME_FILES};
use crate::file_drag::{FileDragEvent, FileDragPort};
use crate::window_sync::UnifiedSwitcherEngine;
use kvm_core::{
    DpiDeltaScaler, DpiScale, EdgeDetector, EdgeTransition, LockFreeDeltaCoalescer, ModifierKey,
    ModifierState, MonitorLink, MonitorRect, MonitorTopology, MouseButtonState, NetworkQuality,
    Options, PeerId, ScreenEdge, StreamCursor, StreamInputEvent, StreamTarget, WindowId,
};
use kvm_input_capture::hub::{CursorHome, Seat};
use kvm_input_capture::logic::vk_to_modifier;
use kvm_input_capture::{CaptureConfig, CapturedInputEvent, InputCapture};
use kvm_input_emulation::{EmulatedInputEvent, InputEmulation};
use kvm_ipc::{DiagnosticsSnapshot, OverlayIpcEvent};
use kvm_proto::{
    CoalescerPump, ControlMessage, FocusOutcome, HybridSession, SessionEvent, TransportSession,
};
use kvm_stream::ScreenRect;
use kvm_window_mgr::WindowManager;
use kvm_window_mgr::mock::MockWindowManager;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;

/// Coordinates bidirectional input capture, 8000Hz mouse coalescing, OS emulation,
/// cross-PC Unified Alt+Tab state, clipboard sync, multi-DPI topology, and SHA-256 icon
/// synchronization over [`HybridSession`].
pub struct SessionCoordinator {
    session: Arc<HybridSession>,
    coalescer: Arc<LockFreeDeltaCoalescer>,
    pump: Arc<CoalescerPump>,
    pump_stop: Arc<AtomicBool>,
    pump_handle: Option<JoinHandle<()>>,
    capture: Box<dyn InputCapture>,
    capture_rx: flume::Receiver<CapturedInputEvent>,
    /// Set when there can be sessions with other PCs next to this one.
    seat: Option<Seat>,
    /// Input from the peer is going on to a third PC, where its user moved the cursor.
    relaying: bool,
    /// The peer got the cursor here while the mouse of this PC was on a third one. When a leave
    /// message follows right away, it was this PC's own mouse coming back the other way round, and
    /// the cursor must stay where it is.
    came_home: Option<Instant>,
    emulation: Box<dyn InputEmulation>,
    switcher: UnifiedSwitcherEngine,
    clipboard_engine: ClipboardSyncEngine,
    clipboard_provider: Box<dyn ClipboardProvider>,
    /// Serves files copied here to the other PC.
    file_server: Option<Arc<FileServer>>,
    /// Pulls files copied on the other PC while they are pasted here.
    file_fetcher: Option<Arc<FileFetcher>>,
    file_drag: Option<Arc<dyn FileDragPort>>,
    /// Since when something is held at the linked edge, and whether it was checked for files.
    file_edge: Option<(Instant, bool)>,
    /// Edge where dragged files are leaving this PC.
    file_exit: Option<(ScreenEdge, EdgeTransition)>,
    /// Files from the peer are being dragged here.
    dragging_peer_files: bool,
    options: Options,
    /// Corner where the cursor waits while the other PC has the mouse.
    parked: Option<(i32, i32)>,
    /// Where the cursor was before it was parked.
    cursor_home: CursorHome,
    displays_changed: Option<Instant>,
    topology: MonitorTopology,
    edge_detector: EdgeDetector,
    dpi_scaler: DpiDeltaScaler,
    overlay_tx: Option<flume::Sender<OverlayIpcEvent>>,
    outbound_modifiers: ModifierState,
    inbound_modifiers: ModifierState,
    outbound_mouse_buttons: MouseButtonState,
    inbound_mouse_buttons: MouseButtonState,
    forwarding_active: bool,
    cursor_locked: bool,
    remote_controlling_us: bool,
    /// The cursor went back to the peer, which has not confirmed it yet. Until then it may still
    /// be sending movement meant for the time it was here.
    returned_cursor: bool,
    ended_by_peer: bool,
    entered_at: Option<Instant>,
    last_input_activity: Instant,
    return_grace: Duration,
    unified_alt_tab: bool,
    p2p_ev_tx: Option<flume::Sender<ControlMessage>>,
    stream_ev_tx: Option<flume::Sender<ControlMessage>>,
    device_ev_tx: Option<flume::Sender<ControlMessage>>,
    drag_stream_tx: Option<flume::Sender<(WindowId, i32, i32)>>,
    drag_release_tx: Option<flume::Sender<()>>,
    exit_fullscreen_tx: Option<flume::Sender<()>>,
    window_streaming_enabled: bool,
    drag_to_stream_enabled: bool,
    extended_display_active: bool,
    drag_edge_since: Option<(WindowId, Instant)>,
    outbound_streams: HashMap<u64, StreamTarget>,
    /// Size of the peer's viewer per stream, and whether the app was maximized at the last look.
    viewer_sizes: HashMap<u64, ((i32, i32), bool)>,
    /// Non-modifier keys a stream viewer is holding down, as `(scan_code, virtual_key)`.
    stream_keys: Vec<(u32, u32)>,
    viewer_return_tx: Option<flume::Sender<WindowId>>,
    drag_held: bool,
    /// Outbound stream whose viewer moved the mouse last.
    pointed_stream: Option<u64>,
    /// Last cursor sent, and the stream it was for.
    sent_cursor: Option<(u64, StreamCursor)>,
    /// Virtual monitors on this PC. Nobody sees them here, so the local cursor must not stay there.
    virtual_rects: Vec<ScreenRect>,
    last_visible_cursor: Option<(i32, i32)>,
    last_hidden_cursor: Option<(i32, i32)>,
    last_viewer_mouse: Option<Instant>,
    /// Last input the peer sent to one of the apps streamed from here.
    last_stream_input: Option<Instant>,
}

impl SessionCoordinator {
    pub fn start(
        session: Arc<HybridSession>,
        capture: Box<dyn InputCapture>,
        emulation: Box<dyn InputEmulation>,
        network_quality: NetworkQuality,
        initial_forwarding: bool,
    ) -> Result<Self, String> {
        Self::start_with_windows(
            session,
            capture,
            emulation,
            Box::new(MockWindowManager::default()),
            None,
            network_quality,
            initial_forwarding,
        )
    }

    pub fn start_with_windows(
        session: Arc<HybridSession>,
        capture: Box<dyn InputCapture>,
        emulation: Box<dyn InputEmulation>,
        window_mgr: Box<dyn WindowManager>,
        overlay_tx: Option<flume::Sender<OverlayIpcEvent>>,
        network_quality: NetworkQuality,
        initial_forwarding: bool,
    ) -> Result<Self, String> {
        // Use a deterministic local peer ID distinct from remote peer ID until explicit wiring.
        Self::start_full(
            session,
            PeerId::from_bytes([0u8; 32]),
            capture,
            emulation,
            window_mgr,
            Box::new(MockClipboardProvider::default()),
            overlay_tx,
            network_quality,
            initial_forwarding,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_full(
        session: Arc<HybridSession>,
        local_peer_id: PeerId,
        mut capture: Box<dyn InputCapture>,
        emulation: Box<dyn InputEmulation>,
        window_mgr: Box<dyn WindowManager>,
        clipboard_provider: Box<dyn ClipboardProvider>,
        overlay_tx: Option<flume::Sender<OverlayIpcEvent>>,
        network_quality: NetworkQuality,
        initial_forwarding: bool,
        clipboard_enabled: bool,
    ) -> Result<Self, String> {
        let seat = capture.seat();
        let coalescer = seat.as_ref().map(Seat::coalescer).unwrap_or_default();
        let cursor_home = seat.as_ref().map(Seat::cursor_home).unwrap_or_default();
        let capture_rx = capture
            .start(CaptureConfig::default(), Arc::clone(&coalescer))
            .map_err(|e| format!("start input capture: {e}"))?;
        capture.set_forwarding_active(initial_forwarding);

        let transport: Arc<dyn TransportSession> = session.clone();
        let pump = Arc::new(CoalescerPump::new(Arc::clone(&coalescer), transport));
        pump.set_paused(!initial_forwarding);
        let pump_stop = Arc::new(AtomicBool::new(false));
        let pump_handle = Some(pump.spawn(network_quality, Arc::clone(&pump_stop)));

        let switcher = UnifiedSwitcherEngine::new(local_peer_id, window_mgr);

        Ok(Self {
            session,
            coalescer,
            pump,
            pump_stop,
            pump_handle,
            capture,
            capture_rx,
            seat,
            relaying: false,
            came_home: None,
            emulation,
            switcher,
            clipboard_engine: ClipboardSyncEngine::new(clipboard_enabled),
            clipboard_provider,
            file_server: None,
            file_fetcher: None,
            file_drag: None,
            file_edge: None,
            file_exit: None,
            dragging_peer_files: false,
            options: Options::default(),
            parked: None,
            cursor_home,
            displays_changed: None,
            topology: MonitorTopology::new(),
            edge_detector: EdgeDetector::default(),
            dpi_scaler: DpiDeltaScaler::default(),
            overlay_tx,
            outbound_modifiers: ModifierState::new(),
            inbound_modifiers: ModifierState::new(),
            outbound_mouse_buttons: MouseButtonState::new(),
            inbound_mouse_buttons: MouseButtonState::new(),
            forwarding_active: initial_forwarding,
            cursor_locked: false,
            remote_controlling_us: false,
            returned_cursor: false,
            ended_by_peer: false,
            entered_at: None,
            last_input_activity: Instant::now(),
            return_grace: Duration::from_millis(120),
            unified_alt_tab: true,
            p2p_ev_tx: None,
            stream_ev_tx: None,
            device_ev_tx: None,
            drag_stream_tx: None,
            drag_release_tx: None,
            exit_fullscreen_tx: None,
            window_streaming_enabled: false,
            drag_to_stream_enabled: true,
            extended_display_active: false,
            drag_edge_since: None,
            outbound_streams: HashMap::new(),
            viewer_sizes: HashMap::new(),
            stream_keys: Vec::new(),
            viewer_return_tx: None,
            drag_held: false,
            pointed_stream: None,
            sent_cursor: None,
            virtual_rects: Vec::new(),
            last_visible_cursor: None,
            last_hidden_cursor: None,
            last_viewer_mouse: None,
            last_stream_input: None,
        })
    }

    pub fn set_p2p_event_sender(&mut self, tx: flume::Sender<ControlMessage>) {
        self.p2p_ev_tx = Some(tx);
    }

    /// Turns on copying files between the PCs. The clipboard provider must paste through
    /// the same `fetcher`.
    pub fn set_file_transfer(&mut self, server: Arc<FileServer>, fetcher: Arc<FileFetcher>) {
        self.file_server = Some(server);
        self.file_fetcher = Some(fetcher);
    }

    /// Turns on dragging files between the PCs. Needs [`Self::set_file_transfer`] as well.
    pub fn set_file_drag(&mut self, port: Arc<dyn FileDragPort>) {
        self.file_drag = Some(port);
    }

    pub fn set_options(&mut self, options: Options) {
        self.options = options;
        self.clipboard_engine.set_options(options);
        self.capture
            .set_hotkeys(options.switch_hotkey, options.lock_hotkey);
    }

    pub const fn options(&self) -> Options {
        self.options
    }

    pub fn set_stream_event_sender(&mut self, tx: flume::Sender<ControlMessage>) {
        self.stream_ev_tx = Some(tx);
    }

    pub fn set_device_event_sender(&mut self, tx: flume::Sender<ControlMessage>) {
        self.device_ev_tx = Some(tx);
    }

    pub fn set_drag_stream_sender(&mut self, tx: flume::Sender<(WindowId, i32, i32)>) {
        self.drag_stream_tx = Some(tx);
    }

    pub fn set_drag_release_tx(&mut self, tx: flume::Sender<()>) {
        self.drag_release_tx = Some(tx);
    }

    pub fn set_exit_fullscreen_tx(&mut self, tx: flume::Sender<()>) {
        self.exit_fullscreen_tx = Some(tx);
    }

    fn maybe_exit_viewer_fullscreen_for_local_window(&self, window_id: WindowId) {
        if let Some(tx) = &self.exit_fullscreen_tx {
            let is_viewer = self.switcher.find_local_window(window_id).is_some_and(|w| {
                w.title.contains("Yest KVM Remote Display Viewer")
                    || w.title.contains("Yest KVM Streamed Window")
                    || w.title.contains("Yest KVM Extended Display")
                    || w.title.contains("Yest KVM Stream")
            });
            if !is_viewer && !self.switcher.viewer_sources().contains_key(&window_id) {
                let _ = tx.try_send(());
            }
        }
    }

    pub fn set_cursor_locked(&mut self, locked: bool) {
        self.cursor_locked = locked;
        if locked {
            self.drag_edge_since = None;
            if self.forwarding_active {
                self.set_forwarding_active(false);
            }
        }
    }

    pub const fn is_cursor_locked(&self) -> bool {
        self.cursor_locked
    }

    pub fn set_extended_display_active(&mut self, active: bool) {
        self.extended_display_active = active;
        if active {
            self.drag_edge_since = None;
        }
    }

    pub const fn is_extended_display_active(&self) -> bool {
        self.extended_display_active
    }

    pub fn set_window_streaming_flags(&mut self, enabled: bool, drag_to_stream: bool) {
        self.window_streaming_enabled = enabled;
        self.drag_to_stream_enabled = drag_to_stream;
        if !enabled || !drag_to_stream {
            self.drag_edge_since = None;
        }
    }

    pub const fn is_window_streaming_enabled(&self) -> bool {
        self.window_streaming_enabled
    }

    pub const fn is_drag_to_stream_enabled(&self) -> bool {
        self.drag_to_stream_enabled
    }

    pub fn register_outbound_stream(&mut self, stream_id: u64, target: StreamTarget) {
        self.outbound_streams.insert(stream_id, target);
        self.hide_streamed_sources();
    }

    pub fn unregister_outbound_stream(&mut self, stream_id: u64) {
        self.viewer_sizes.remove(&stream_id);
        if self.outbound_streams.remove(&stream_id).is_some() {
            self.hide_streamed_sources();
            self.release_stream_input();
        }
    }

    /// Releases every key and button that stream viewers are holding on this PC.
    fn release_stream_input(&mut self) {
        for (scan_code, virtual_key) in std::mem::take(&mut self.stream_keys) {
            if let Err(e) = self.emulation.emit(EmulatedInputEvent::Key {
                scan_code,
                virtual_key,
                pressed: false,
            }) {
                tracing::warn!("failed releasing a streamed key: {e}");
            }
        }
        self.release_local_inbound_modifiers();
    }

    pub fn clear_outbound_streams(&mut self) {
        self.release_stream_input();
        self.outbound_streams.clear();
        self.viewer_sizes.clear();
        self.hide_streamed_sources();
        self.extended_display_active = false;
    }

    pub fn send_control_message(&self, msg: ControlMessage) -> Result<(), String> {
        self.session.send_control(msg).map_err(|e| e.to_string())
    }

    pub fn coalescer(&self) -> &Arc<LockFreeDeltaCoalescer> {
        &self.coalescer
    }

    pub fn pump(&self) -> &Arc<CoalescerPump> {
        &self.pump
    }

    pub fn switcher(&self) -> &UnifiedSwitcherEngine {
        &self.switcher
    }

    pub fn switcher_mut(&mut self) -> &mut UnifiedSwitcherEngine {
        &mut self.switcher
    }

    pub fn set_forwarding_active(&mut self, active: bool) {
        if self.forwarding_active && !active {
            self.release_remote_modifiers_and_leave();
            self.parked = None;
        }
        if active {
            // Only one PC controls the other; a stale flag here would block the screen edge.
            self.remote_controlling_us = false;
            self.entered_at = None;
        }
        self.forwarding_active = active;
        self.pump.set_paused(!active);
        self.capture.set_forwarding_active(active);
    }

    /// Whether this session has what only one can have: Alt+Tab over both PCs and streaming.
    fn is_main(&self) -> bool {
        self.seat.as_ref().is_none_or(Seat::is_main)
    }

    /// The mouse and keyboard are on a third PC.
    fn away_with_another(&self) -> bool {
        self.seat.as_ref().is_some_and(Seat::other_has_turn)
    }

    /// Hands input of the peer on when its user moved the cursor from here to a third PC.
    fn relay(&mut self, event: CapturedInputEvent) -> bool {
        let relayed =
            self.remote_controlling_us && self.seat.as_ref().is_some_and(|seat| seat.relay(event));
        if relayed && !self.relaying {
            // Their release will go to the third PC.
            self.release_local_inbound_modifiers();
        }
        self.relaying = relayed;
        relayed
    }

    /// The peer no longer controls this PC, so nor the PC it reached through this one. It may not
    /// have sent anything there yet, so `relaying` doesn't tell.
    fn end_relay(&mut self) {
        self.relaying = false;
        if self.remote_controlling_us
            && let Some(seat) = &self.seat
        {
            seat.end_other_turn();
        }
    }

    pub fn is_overlay_active(&self) -> bool {
        self.switcher.overlay().active
    }

    pub fn idle_since_input(&self) -> Duration {
        self.last_input_activity.elapsed()
    }

    pub fn set_mouse_scale(&mut self, dpi_scaling_enabled: bool, sensitivity_pct: u16) {
        self.dpi_scaler.set_enabled(dpi_scaling_enabled);
        self.dpi_scaler.set_sensitivity_pct(sensitivity_pct);
    }

    pub const fn is_dpi_scaling_enabled(&self) -> bool {
        self.dpi_scaler.is_enabled()
    }

    pub const fn mouse_sensitivity_pct(&self) -> u16 {
        self.dpi_scaler.sensitivity_pct()
    }

    pub fn is_forwarding_active(&self) -> bool {
        self.forwarding_active
    }

    /// Toggles whether `Alt+Tab` opens yestkvm's cross-PC switcher (`true`) or passes
    /// directly through to Windows's native OS Alt+Tab switcher (`false`).
    pub fn set_unified_alt_tab(&mut self, enabled: bool) {
        self.unified_alt_tab = enabled;
        self.capture.set_swallow_alt_tab(enabled);
        self.switcher.set_thumbnails_enabled(enabled);
        if !enabled {
            self.switcher.cancel_overlay();
            self.capture.set_overlay_active(false);
            self.emit_overlay_event(OverlayIpcEvent::Hide);
        }
    }

    pub fn is_unified_alt_tab(&self) -> bool {
        self.unified_alt_tab
    }

    pub fn is_remote_controlling_us(&self) -> bool {
        self.remote_controlling_us
    }

    pub fn set_return_grace(&mut self, grace: Duration) {
        self.return_grace = grace;
    }

    /// Triggers a live microsecond RTT probe on the transport session.
    pub fn probe_latency(&self) {
        self.session.send_ping_now();
    }

    /// Reclaims local mouse/keyboard focus cleanly, parking or resetting remote state.
    pub fn panic_reclaim(&mut self) {
        self.switcher.cancel_overlay();
        self.capture.set_overlay_active(false);
        self.emit_overlay_event(OverlayIpcEvent::Hide);
        self.edge_detector.mark_returned();
        self.set_forwarding_active(false);
        self.remote_controlling_us = false;
        self.entered_at = None;
        if let Some((cx, cy)) = self.topology.primary_center(self.switcher.local_peer_id()) {
            let _ = self
                .emulation
                .emit(EmulatedInputEvent::MouseMoveAbs { x: cx, y: cy });
        }
    }

    fn park_local_cursor(&mut self) {
        if self.parked.is_none() {
            // With another PC in between it is still parked from before.
            if !self.away_with_another() {
                *self.cursor_home.lock().expect("cursor home poisoned") = self
                    .switcher
                    .cursor_pos()
                    .filter(|(x, y)| !self.on_virtual_monitor(*x, *y));
            }
        }
        self.parked = self
            .topology
            .primary_park_corner(self.switcher.local_peer_id());
        if let Some((px, py)) = self.parked {
            let _ = self
                .emulation
                .emit(EmulatedInputEvent::MouseMoveAbs { x: px, y: py });
        }
    }

    /// The monitors of this PC changed. Windows moves the cursor when that happens.
    pub fn note_display_change(&mut self) {
        self.displays_changed = Some(Instant::now());
    }

    /// Puts the cursor back in its corner when Windows moved it out while the other PC has the
    /// mouse. Turning off the virtual monitor leaves it in the middle of the screen, where it
    /// looks like a second cursor that is stuck.
    pub fn keep_cursor_parked(&mut self) {
        const SETTLE: Duration = Duration::from_secs(3);
        const NEAR: i32 = 2;
        let Some((px, py)) = self.parked else { return };
        let Some((x, y)) = self.switcher.cursor_pos() else {
            return;
        };
        let near = |(ax, ay): (i32, i32)| (x - ax).abs() <= NEAR && (y - ay).abs() <= NEAR;
        // A viewer on the other PC moves this cursor to use a streamed app.
        let viewer_uses_it = self
            .pointed_stream
            .is_some_and(|id| self.outbound_streams.contains_key(&id));
        if near((px, py)) || viewer_uses_it {
            return;
        }
        let centred = self
            .topology
            .primary_center(self.switcher.local_peer_id())
            .is_some_and(near);
        let displays_changed = self
            .displays_changed
            .is_some_and(|at| at.elapsed() < SETTLE);
        if self.forwarding_active || (centred && displays_changed) {
            tracing::info!(x, y, "the waiting cursor was moved, parking it again");
            self.park_local_cursor();
        } else if !centred {
            // In the centre it may be Windows, whose word about the monitors comes later.
            // Someone is using the mouse of this PC.
            self.parked = None;
        }
    }

    /// Moves the mouse and keyboard to the other PC, or back when they are there.
    pub fn switch_pc(&mut self) {
        if self.forwarding_active {
            self.edge_detector.mark_returned();
            self.set_forwarding_active(false);
            self.restore_cursor();
            return;
        }
        if self.cursor_locked {
            return;
        }
        // Their release goes to the other PC, so let go of the hotkey's own modifiers here. The
        // unused key in between keeps Alt and Win from opening a menu.
        for pressed in [true, false] {
            let _ = self.emulation.emit(EmulatedInputEvent::Key {
                scan_code: 0,
                virtual_key: 0xE8,
                pressed,
            });
        }
        let _ = self.emulation.release_modifiers(&[
            ModifierKey::LeftCtrl,
            ModifierKey::RightCtrl,
            ModifierKey::LeftAlt,
            ModifierKey::RightAlt,
            ModifierKey::LeftShift,
            ModifierKey::RightShift,
            ModifierKey::LeftMeta,
            ModifierKey::RightMeta,
        ]);
        self.release_local_inbound_modifiers();
        self.hand_off_to_peer(ControlMessage::SwitchEnter);
    }

    /// Puts the cursor where it was before the other PC got the mouse.
    fn restore_cursor(&mut self) {
        let local = self.switcher.local_peer_id();
        let home = self
            .cursor_home
            .lock()
            .expect("cursor home poisoned")
            .take();
        if let Some((x, y)) = home.or_else(|| self.topology.primary_center(local)) {
            let _ = self
                .emulation
                .emit(EmulatedInputEvent::MouseMoveAbs { x, y });
        }
    }

    /// Incorporates newly captured local thumbnails, notifies local UI, and syncs to remote peer.
    pub fn apply_local_thumbnails(&mut self, captured: Vec<(WindowId, Vec<u8>)>) {
        let (loaded, updated_snapshot) = self.switcher.apply_local_thumbnails(captured);
        for (hash, width, height, rgba) in loaded {
            self.emit_overlay_event(OverlayIpcEvent::IconLoaded {
                hash,
                width,
                height,
                rgba,
            });
        }
        if let Some(msg) = updated_snapshot {
            let _ = self.session.send_control(msg);
        }
    }

    /// Exports live RTT, packet, clipboard, input, and cache telemetry for diagnostics views.
    pub fn diagnostics_snapshot(&self, remote_peer_name: &str) -> DiagnosticsSnapshot {
        let net = self.session.metrics_snapshot();
        let input_state = if self.forwarding_active {
            format!("Controlling {remote_peer_name}")
        } else if self.remote_controlling_us {
            format!("Controlled by {remote_peer_name}")
        } else if self.cursor_locked {
            "Local PC (Cursor Locked)".into()
        } else {
            "Local PC".into()
        };
        DiagnosticsSnapshot {
            rtt_us: net.rtt_us,
            rtt_min_us: net.rtt_min_us,
            rtt_avg_us: net.rtt_avg_us,
            jitter_us: net.jitter_us,
            udp_tx_packets: net.udp_tx_packets,
            udp_rx_packets: net.udp_rx_packets,
            udp_dropped_packets: net.udp_dropped_packets,
            tcp_tx_messages: net.tcp_tx_messages,
            tcp_rx_messages: net.tcp_rx_messages,
            uptime_secs: net.uptime_secs,
            remote_endpoint: net.remote_endpoint,
            input_state,
            network_quality: net.network_quality,
            clipboard_tx_count: self.clipboard_engine.sent_count(),
            clipboard_rx_count: self.clipboard_engine.received_count(),
            clipboard_last_event: self.clipboard_engine.last_event().to_string(),
            tracked_windows: self.switcher.aggregator().len(),
            cached_icons: self.switcher.cached_icon_count(),
            cached_thumbnails: self.switcher.cached_thumbnail_count(),
        }
    }

    /// Gracefully closes the underlying hybrid transport session so standby can resume.
    pub fn close_session(&self) {
        self.session.close();
    }

    pub fn emulation_mut(&mut self) -> &mut dyn InputEmulation {
        self.emulation.as_mut()
    }

    pub fn clipboard_engine(&self) -> &ClipboardSyncEngine {
        &self.clipboard_engine
    }

    pub fn set_clipboard_enabled(&mut self, enabled: bool) {
        self.clipboard_engine.set_enabled(enabled);
    }

    pub fn is_clipboard_enabled(&self) -> bool {
        self.clipboard_engine.is_enabled()
    }

    pub fn topology(&self) -> &MonitorTopology {
        &self.topology
    }

    pub fn topology_mut(&mut self) -> &mut MonitorTopology {
        &mut self.topology
    }

    pub fn add_monitor_link(&mut self, link: MonitorLink) {
        self.topology.add_link(link);
    }

    /// Adds a monitor edge link locally together with its reciprocal return edge and syncs
    /// the reciprocal link to the remote peer so cursor movement behaves like 1 PC / 2 monitors.
    pub fn set_monitor_link_and_sync(&mut self, link: MonitorLink) {
        self.topology.add_link(link.clone());
        let reciprocal = MonitorLink {
            source_peer: link.target_peer,
            source_monitor_id: link.target_monitor_id.clone(),
            source_edge: link.source_edge.opposite(),
            target_peer: link.source_peer,
            target_monitor_id: link.source_monitor_id,
        };
        self.topology.add_link(reciprocal.clone());
        let _ = self
            .session
            .send_control(ControlMessage::MonitorLinkSync { link: reciprocal });
    }

    pub fn dpi_scaler(&self) -> &DpiDeltaScaler {
        &self.dpi_scaler
    }

    pub fn edge_detector_mut(&mut self) -> &mut EdgeDetector {
        &mut self.edge_detector
    }

    /// Enumerates local active windows and transmits an updated `WindowListSnapshot` to the peer.
    pub fn sync_local_windows(&mut self) -> Result<(), String> {
        let snapshot = self.switcher.refresh_local_windows()?;
        let _ = self.session.send_control(snapshot);
        Ok(())
    }

    /// Enumerates local physical displays and broadcasts `MonitorTopologySync` to the peer.
    pub fn sync_local_monitors(&mut self) -> Result<Vec<MonitorRect>, String> {
        let mut monitors = self.switcher.list_local_monitors()?;
        // The virtual monitor belongs to the stream, not to the KVM edge layout.
        let virtual_outputs: Vec<_> = kvm_stream::probe_display_outputs()
            .into_iter()
            .filter(|o| o.is_virtual)
            .collect();
        self.set_virtual_rects(
            virtual_outputs
                .iter()
                .map(|o| (o.x, o.y, o.x + o.width, o.y + o.height))
                .collect(),
        );
        let virtual_ids: Vec<String> = virtual_outputs.into_iter().map(|o| o.monitor_id).collect();
        if monitors.iter().any(|m| !virtual_ids.contains(&m.id)) {
            monitors.retain(|m| !virtual_ids.contains(&m.id));
        }
        let local_peer = self.switcher.local_peer_id();
        self.topology
            .set_peer_monitors(local_peer, monitors.clone());
        self.refresh_dpi_scaler();
        let _ = self
            .session
            .send_control(ControlMessage::MonitorTopologySync {
                peer_id: local_peer,
                monitors: monitors.clone(),
            });
        Ok(monitors)
    }

    /// Polls local clipboard changes and sends chunked `Bulk` frames if modified.
    pub fn sync_clipboard_now(&mut self) -> Result<usize, String> {
        let msgs = self
            .clipboard_engine
            .poll_local_changes(self.clipboard_provider.as_ref())?;
        let count = msgs.len();
        for msg in msgs {
            let _ = self.session.send_control(msg);
        }
        if let Some((offer_id, paths)) = self.clipboard_engine.take_file_offer()
            && let Some(server) = &self.file_server
        {
            server.offer(offer_id, paths);
        }
        if let Some(problem) = self.file_server.as_ref().and_then(|s| s.take_problem()) {
            self.clipboard_engine.note_event(problem);
        }
        Ok(count)
    }

    /// `(left, top, right, bottom)` of every virtual monitor on this PC.
    pub fn virtual_rects(&self) -> &[ScreenRect] {
        &self.virtual_rects
    }

    pub fn set_virtual_rects(&mut self, rects: Vec<ScreenRect>) {
        self.virtual_rects = rects;
    }

    fn on_virtual_monitor(&self, x: i32, y: i32) -> bool {
        self.virtual_rects
            .iter()
            .any(|r| x >= r.0 && x < r.2 && y >= r.1 && y < r.3)
    }

    /// The peer clicking in a parked app moves this PC's cursor onto the virtual monitor. Bring it
    /// back once it moves without the peer's input, which means someone is using the mouse here.
    fn bring_cursor_back(&mut self, x: i32, y: i32) {
        const PEER_ACTIVE: Duration = Duration::from_millis(250);
        let moved = self.last_hidden_cursor.replace((x, y)) != Some((x, y));
        let peer_active = self.inbound_mouse_buttons.any_pressed()
            || self
                .last_viewer_mouse
                .is_some_and(|t| t.elapsed() < PEER_ACTIVE);
        if !moved || peer_active {
            return;
        }
        if let Some((x, y)) = self
            .last_visible_cursor
            .or_else(|| self.topology.primary_center(self.switcher.local_peer_id()))
        {
            let _ = self
                .emulation
                .emit(EmulatedInputEvent::MouseMoveAbs { x, y });
        }
    }

    /// A window that may be handed to the peer: any local app, or a viewer going back home.
    fn dragged_window(&self) -> Option<WindowId> {
        if !self.window_streaming_enabled {
            return None;
        }
        self.switcher.dragged_viewer().or_else(|| {
            self.drag_to_stream_enabled
                .then(|| self.switcher.active_drag_window())
                .flatten()
        })
    }

    /// Hands a window held at the linked edge for 50 ms to the peer, and the mouse with it.
    fn process_window_drag(
        &mut self,
        window: WindowId,
        x: i32,
        y: i32,
    ) -> Option<(ScreenEdge, EdgeTransition)> {
        const HOLD: Duration = Duration::from_millis(50);
        const INWARD_PX: i32 = 64;
        let at_edge = self
            .topology
            .detect_edge_crossing_at(self.switcher.local_peer_id(), x, y, 3)
            .filter(|(_, t)| t.target_peer == self.session.peer_id());
        let Some((edge, transition)) = at_edge else {
            self.drag_edge_since = None;
            return None;
        };
        match self.drag_edge_since {
            Some((held, since)) if held == window => {
                if since.elapsed() < HOLD {
                    return None;
                }
            }
            _ => {
                self.drag_edge_since = Some((window, Instant::now()));
                return None;
            }
        }
        self.drag_edge_since = None;

        // Leave the edge before ending the drag, or Windows snaps the window to half the screen.
        let (ix, iy) = match edge {
            ScreenEdge::Left => (x + INWARD_PX, y),
            ScreenEdge::Right => (x - INWARD_PX, y),
            ScreenEdge::Top => (x, y + INWARD_PX),
            ScreenEdge::Bottom => (x, y - INWARD_PX),
        };
        let _ = self
            .emulation
            .emit(EmulatedInputEvent::MouseMoveAbs { x: ix, y: iy });
        self.switcher.cancel_drag_and_clamp(window);
        self.move_drag_to_peer(edge, &transition);
        if self.switcher.viewer_sources().contains_key(&window) {
            if let Some(tx) = &self.viewer_return_tx {
                let _ = tx.try_send(window);
            }
        } else if let Some(tx) = &self.drag_stream_tx {
            let _ = tx.try_send((window, transition.x, transition.y));
        }
        Some((edge, transition))
    }

    /// Hands the mouse to the peer while its left button is held for a drag.
    fn move_drag_to_peer(&mut self, edge: ScreenEdge, transition: &EdgeTransition) {
        let by_peer = self.remote_controlling_us && self.inbound_mouse_buttons.any_pressed();
        tracing::info!(by_peer, "drag moves to the other PC");
        self.edge_detector.mark_returned();
        self.remote_controlling_us = false;
        self.entered_at = None;
        if by_peer {
            self.return_cursor(edge, transition);
        } else {
            // The real release is swallowed once input goes to the peer, which would leave the
            // button down here.
            let _ = self.emulation.emit(EmulatedInputEvent::MouseButton {
                button: 1,
                pressed: false,
            });
            let _ = self.pump.flush_now();
            let _ = self.session.send_control(ControlMessage::ScreenEdgeEnter {
                x: transition.x,
                y: transition.y,
            });
            self.set_forwarding_active(true);
            self.park_local_cursor();
        }
    }

    /// Something held at the linked edge for 50 ms may be a file drag. Asks Windows once.
    fn look_for_file_drag(&mut self, x: i32, y: i32) {
        const HOLD: Duration = Duration::from_millis(50);
        let Some(port) = &self.file_drag else { return };
        let crossing = (self.options.drag_files
            && !self.dragging_peer_files
            && self.switcher.any_mouse_button_held())
        .then(|| {
            self.topology
                .detect_edge_crossing_at(self.switcher.local_peer_id(), x, y, 3)
        })
        .flatten()
        .filter(|(_, t)| t.target_peer == self.session.peer_id());
        let Some(crossing) = crossing else {
            self.file_edge = None;
            return;
        };
        match &mut self.file_edge {
            None => self.file_edge = Some((Instant::now(), false)),
            Some((since, asked)) if !*asked && since.elapsed() >= HOLD => {
                *asked = true;
                self.file_exit = Some(crossing);
                port.catch(x, y);
            }
            Some(_) => {}
        }
    }

    pub fn handle_file_drag(&mut self, event: FileDragEvent) {
        let left = |pressed| EmulatedInputEvent::MouseButton { button: 1, pressed };
        match event {
            FileDragEvent::Caught => {
                // Dropped here; the drag goes on over there.
                if self.file_exit.is_some() {
                    let _ = self.emulation.emit(left(false));
                }
            }
            FileDragEvent::Taken(paths) => {
                let (Some((edge, transition)), Some(server)) =
                    (self.file_exit.take(), self.file_server.clone())
                else {
                    return;
                };
                self.move_drag_to_peer(edge, &transition);
                if self.forwarding_active {
                    // The real button is still down, so the peer needs its release later.
                    self.outbound_mouse_buttons.set_pressed(1, true);
                }
                server.offer_drag(paths);
            }
            FileDragEvent::Ready => {
                if !self.drag_held || self.forwarding_active {
                    self.stop_dragging_peer_files();
                    return;
                }
                if self.remote_controlling_us {
                    self.inbound_mouse_buttons.set_pressed(1, true);
                }
                let _ = self.emulation.emit(left(true));
            }
            FileDragEvent::Finished => self.dragging_peer_files = false,
        }
    }

    /// The list of the files the peer's user is dragging here has arrived.
    fn drag_peer_files(&mut self) {
        let Some(manifest) = self.clipboard_engine.take_dragged_files() else {
            return;
        };
        if let Some(port) = &self.file_drag
            && self.drag_held
            && !self.forwarding_active
        {
            self.dragging_peer_files = true;
            port.start(manifest);
        }
    }

    fn stop_dragging_peer_files(&mut self) {
        if std::mem::take(&mut self.dragging_peer_files)
            && let Some(port) = &self.file_drag
        {
            port.cancel();
        }
    }

    /// Gives the cursor back to the peer that is controlling this PC.
    fn return_cursor(&mut self, edge: ScreenEdge, transition: &EdgeTransition) {
        self.remote_controlling_us = false;
        self.entered_at = None;
        self.returned_cursor = true;
        self.release_local_inbound_modifiers();
        self.park_local_cursor();
        let _ = self.session.send_control(ControlMessage::ScreenEdgeReturn {
            edge,
            x: transition.x,
            y: transition.y,
        });
    }

    /// Whether a window arriving from the peer should still follow the cursor.
    pub const fn is_drag_held(&self) -> bool {
        self.drag_held
    }

    fn end_drag(&mut self) {
        self.drag_held = false;
        if self.dragging_peer_files && !self.remote_controlling_us {
            // The real release may have come just before the button was pressed for the drag.
            let _ = self.emulation.emit(EmulatedInputEvent::MouseButton {
                button: 1,
                pressed: false,
            });
        }
        if let Some(tx) = &self.drag_release_tx {
            let _ = tx.try_send(());
        }
    }

    pub fn set_viewer_return_sender(&mut self, tx: flume::Sender<WindowId>) {
        self.viewer_return_tx = Some(tx);
    }

    /// Records which local viewer windows show which peer windows.
    pub fn set_viewer_windows(&mut self, viewers: &HashMap<WindowId, WindowId>) {
        let peer = self.session.peer_id();
        let sources: HashMap<_, _> = viewers
            .iter()
            .map(|(viewer, source)| (*viewer, (peer, *source)))
            .collect();
        if &sources == self.switcher.viewer_sources() {
            return;
        }
        self.switcher.set_viewer_sources(sources);
        self.hide_streamed_sources();
        let _ = self.sync_local_windows();
    }

    /// A streamed app on the virtual monitor has the size of the peer's viewer. When it gets
    /// maximized there it would fill the virtual monitor instead and no longer fit the viewer, so
    /// it goes back to that size.
    pub fn keep_viewer_sizes(&mut self) {
        for (stream_id, (size, was_maximized)) in &mut self.viewer_sizes {
            let Some(StreamTarget::Window(window)) = self.outbound_streams.get(stream_id) else {
                continue;
            };
            let maximized = kvm_stream::is_maximized(window.0);
            // Only once per maximize: an app may refuse to be restored.
            if maximized && !*was_maximized {
                kvm_stream::resize_parked_window(window.0, *size, &self.virtual_rects);
            }
            *was_maximized = maximized;
        }
    }

    /// Sends the cursor to the viewer that is pointing at a streamed window, when it changes.
    pub fn sync_stream_cursor(&mut self) {
        let Some(stream_id) = self.pointed_stream else {
            return;
        };
        let Some(StreamTarget::Window(window)) = self.outbound_streams.get(&stream_id) else {
            self.pointed_stream = None;
            return;
        };
        // Elsewhere on this PC the cursor belongs to whoever is using it here.
        let over_window = self
            .switcher
            .cursor_pos()
            .zip(self.switcher.window_capture_rect(*window))
            .is_some_and(|((x, y), (l, t, w, h))| x >= l && y >= t && x < l + w && y < t + h);
        if !over_window {
            return;
        }
        let Some(cursor) = self.switcher.cursor_shape() else {
            return;
        };
        let next = (stream_id, cursor);
        if self.sent_cursor.as_ref() == Some(&next) {
            return;
        }
        let _ = self
            .session
            .send_control(ControlMessage::WindowStreamCursor {
                stream_id,
                cursor: next.1.clone(),
            });
        self.sent_cursor = Some(next);
    }

    /// Icon of a window on the peer, once it has arrived: hash, width, height and RGBA pixels.
    pub fn peer_window_icon(&self, window: WindowId) -> Option<([u8; 32], u32, u32, Vec<u8>)> {
        let peer = self.session.peer_id();
        let hash = self.switcher.aggregator().get(peer, window)?.icon_hash?;
        let (width, height, rgba) = self.switcher.get_cached_icon(&hash)?;
        Some((hash, width, height, rgba))
    }

    pub const fn has_pointed_stream(&self) -> bool {
        self.pointed_stream.is_some()
    }

    /// A streamed app is listed once, as its window on the PC where it is shown.
    fn hide_streamed_sources(&mut self) {
        let local = self.switcher.local_peer_id();
        let hidden = self
            .outbound_streams
            .values()
            .filter_map(|t| match t {
                StreamTarget::Window(id) => Some((local, *id)),
                StreamTarget::Display { .. } => None,
            })
            .chain(self.switcher.viewer_sources().values().copied())
            .collect();
        self.switcher.set_hidden_windows(hidden);
    }

    /// Evaluates cursor position for screen-edge transition to the connected remote peer.
    pub fn process_local_cursor_pos(
        &mut self,
        cursor_x: i32,
        cursor_y: i32,
    ) -> Option<(ScreenEdge, EdgeTransition)> {
        if self.away_with_another() {
            return None;
        }
        if self.on_virtual_monitor(cursor_x, cursor_y) {
            self.drag_edge_since = None;
            if self.is_main() {
                self.bring_cursor_back(cursor_x, cursor_y);
            }
            return None;
        }
        self.last_hidden_cursor = None;
        self.last_visible_cursor = Some((cursor_x, cursor_y));
        if self.forwarding_active || self.extended_display_active || self.cursor_locked {
            self.drag_edge_since = None;
            return None;
        }
        if let Some(window) = self.dragged_window() {
            return self.process_window_drag(window, cursor_x, cursor_y);
        }
        self.look_for_file_drag(cursor_x, cursor_y);
        // The peer's own movement decides when it goes back; see `check_return_edge`.
        if self.remote_controlling_us {
            self.drag_edge_since = None;
            return None;
        }
        let local_peer = self.switcher.local_peer_id();
        self.drag_edge_since = None;
        if self.switcher.any_mouse_button_held() {
            return None;
        }
        let (edge, transition) =
            self.edge_detector
                .check_cursor(&self.topology, local_peer, cursor_x, cursor_y)?;
        if transition.target_peer != self.session.peer_id() {
            return None;
        }
        let _ = self.pump.flush_now();
        let _ = self.session.send_control(ControlMessage::ScreenEdgeEnter {
            x: transition.x,
            y: transition.y,
        });
        self.set_forwarding_active(true);
        self.park_local_cursor();
        Some((edge, transition))
    }

    /// Focuses either a local window or asks the connected remote peer to escalate focus.
    pub fn focus_window_via_ipc(
        &mut self,
        target_peer: PeerId,
        window_id: WindowId,
    ) -> FocusOutcome {
        self.switcher.cancel_overlay();
        self.capture.set_overlay_active(false);
        self.emit_overlay_event(OverlayIpcEvent::Hide);
        self.switcher.bump_window_mru(target_peer, window_id);

        if target_peer == self.switcher.local_peer_id() {
            self.maybe_exit_viewer_fullscreen_for_local_window(window_id);
            let was_remote = self.forwarding_active;
            self.edge_detector.mark_returned();
            self.set_forwarding_active(false);
            let (outcome, center) = self.switcher.focus_local(window_id, was_remote);
            if was_remote
                && let Some((cx, cy)) = center.or_else(|| self.topology.primary_center(target_peer))
            {
                let _ = self
                    .emulation
                    .emit(EmulatedInputEvent::MouseMoveAbs { x: cx, y: cy });
            }
            outcome
        } else {
            self.hand_off_to_peer(ControlMessage::FocusWindowReq {
                window_id,
                warp_cursor: true,
            });
            FocusOutcome::Focused
        }
    }

    /// Moves the mouse and keyboard to the peer along with `request`, which tells it what to show.
    fn hand_off_to_peer(&mut self, request: ControlMessage) {
        let _ = self.pump.flush_now();
        self.edge_detector.mark_returned();
        self.park_local_cursor();
        let _ = self.session.send_control(request);
        self.set_forwarding_active(true);
    }

    /// An app streamed from here was clicked on this PC, where it cannot be seen. Its window on the
    /// peer comes to the front, or is minimized when it already is. The mouse stays where it is.
    pub fn toggle_sent_app_on_peer(&self, stream_id: u64) {
        let _ = self
            .session
            .send_control(ControlMessage::WindowStreamToggle { stream_id });
    }

    /// Whether the peer sent input to an app streamed from here within `within`.
    pub fn peer_used_sent_app_within(&self, within: Duration) -> bool {
        self.last_stream_input.is_some_and(|t| t.elapsed() < within)
    }

    /// The peer's mouse and keyboard work on this PC from now on.
    fn controlled_by_peer(&mut self) {
        self.parked = None;
        self.forwarding_active = false;
        self.pump.set_paused(true);
        self.capture.set_forwarding_active(false);
        self.remote_controlling_us = true;
        self.returned_cursor = false;
        self.relaying = false;
        self.came_home = None;
        if let Some(seat) = self.seat.as_ref().filter(|s| s.other_has_turn()) {
            seat.end_other_turn();
            self.came_home = Some(Instant::now());
        }
        self.entered_at = Some(Instant::now());
        self.edge_detector.mark_returned();
    }

    /// The peer handed the mouse and keyboard over to bring up `window_id` here.
    pub fn take_focus_from_peer(&mut self, window_id: WindowId, warp_cursor: bool) -> FocusOutcome {
        self.last_input_activity = Instant::now();
        self.controlled_by_peer();
        self.maybe_exit_viewer_fullscreen_for_local_window(window_id);
        let (outcome, center) = self.switcher.focus_local(window_id, warp_cursor);
        if warp_cursor {
            let target_pos =
                center.or_else(|| self.topology.primary_center(self.switcher.local_peer_id()));
            if let Some((cx, cy)) = target_pos
                && let Err(err) = self
                    .emulation
                    .emit(EmulatedInputEvent::MouseMoveAbs { x: cx, y: cy })
            {
                tracing::warn!(%err, "warp cursor to focused window skipped (UIPI)");
            }
        }
        outcome
    }

    fn refresh_dpi_scaler(&mut self) {
        let remote_dpi = self
            .topology
            .peer_monitors(self.session.peer_id())
            .first()
            .map(|m| m.dpi_scale)
            .unwrap_or(DpiScale::STANDARD);
        let local_dpi = self
            .topology
            .peer_monitors(self.switcher.local_peer_id())
            .first()
            .map(|m| m.dpi_scale)
            .unwrap_or(DpiScale::STANDARD);
        self.dpi_scaler.set_scales(remote_dpi, local_dpi);
    }

    /// True when the user disconnected on the other PC. Call it once the session is over: it also
    /// looks through events that arrived before the connection closed but were never handled.
    pub fn ended_by_peer(&mut self) -> bool {
        while let Ok(event) = self.session.events().try_recv() {
            self.ended_by_peer |=
                matches!(event, SessionEvent::Control(ControlMessage::SessionEnd));
        }
        self.ended_by_peer
    }

    /// Processes one outbound or inbound event, returning `Ok(Some(reason))` upon disconnect.
    pub async fn step(&mut self) -> Result<Option<String>, String> {
        tokio::select! {
            ev = self.capture_rx.recv_async() => {
                match ev {
                    Ok(captured) => self.handle_captured(captured)?,
                    Err(_) => return Ok(Some("local input capture stopped".into())),
                }
                Ok(None)
            }
            net_ev = self.session.events().recv_async() => {
                match net_ev {
                    Ok(SessionEvent::FastDelta(dgram)) => {
                        self.last_input_activity = Instant::now();
                        let mut acc_dx = i64::from(dgram.dx);
                        let mut acc_dy = i64::from(dgram.dy);
                        let mut deferred: Option<SessionEvent> = None;
                        while let Ok(next_ev) = self.session.events().try_recv() {
                            match next_ev {
                                SessionEvent::FastDelta(more) => {
                                    acc_dx += i64::from(more.dx);
                                    acc_dy += i64::from(more.dy);
                                }
                                other => {
                                    deferred = Some(other);
                                    break;
                                }
                            }
                        }
                        let (dx, dy) = self.dpi_scaler.scale_delta(
                            acc_dx.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
                            acc_dy.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
                        );
                        let relayed = self.relay(CapturedInputEvent::MouseDelta {
                            dx: acc_dx.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
                            dy: acc_dy.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
                        });
                        // Moving the parked cursor could push it over an edge, and this PC would
                        // then take over the peer with the peer's own mouse.
                        if !relayed
                            && (dx != 0 || dy != 0)
                            && !self.returned_cursor
                            && let Err(err) = self
                                .emulation
                                .emit(EmulatedInputEvent::MouseMoveDelta { dx, dy })
                        {
                            tracing::warn!(%err, "mouse delta skipped (UIPI or desktop state)");
                        }
                        if self.remote_controlling_us
                            && !relayed
                            && !self.inbound_mouse_buttons.any_pressed()
                            && self
                                .entered_at
                                .is_none_or(|t| t.elapsed() >= self.return_grace)
                            && let Some((cx, cy)) = self.switcher.cursor_pos()
                            && let Some((edge, transition)) = self.edge_detector.check_return_edge(
                                &self.topology,
                                self.switcher.local_peer_id(),
                                self.session.peer_id(),
                                cx,
                                cy,
                                dx,
                                dy,
                            )
                        {
                            self.return_cursor(edge, &transition);
                        }
                        match deferred {
                            Some(SessionEvent::Control(msg)) => {
                                self.handle_remote_control(msg)?;
                                Ok(None)
                            }
                            Some(SessionEvent::Disconnected(reason)) => {
                                self.release_local_inbound_modifiers();
                                self.switcher.remove_peer(self.session.peer_id());
                                self.topology.remove_peer(self.session.peer_id());
                                Ok(Some(reason))
                            }
                            _ => Ok(None),
                        }
                    }
                    Ok(SessionEvent::Control(msg)) => {
                        self.handle_remote_control(msg)?;
                        Ok(None)
                    }
                    Ok(SessionEvent::Disconnected(reason)) => {
                        self.release_local_inbound_modifiers();
                        self.switcher.remove_peer(self.session.peer_id());
                        self.topology.remove_peer(self.session.peer_id());
                        Ok(Some(reason))
                    }
                    Err(_) => {
                        self.release_local_inbound_modifiers();
                        self.switcher.remove_peer(self.session.peer_id());
                        self.topology.remove_peer(self.session.peer_id());
                        Ok(Some("session event channel closed".into()))
                    }
                }
            }
        }
    }

    /// Runs the coordinator loop until the peer disconnects or local capture ends.
    pub async fn run_until_disconnect(&mut self) -> Result<String, String> {
        loop {
            if let Some(reason) = self.step().await? {
                return Ok(reason);
            }
        }
    }

    fn emit_overlay_event(&self, event: OverlayIpcEvent) {
        if let Some(tx) = &self.overlay_tx {
            let _ = tx.try_send(event);
        }
    }

    fn emit_overlay_update(&self) {
        let overlay = self.switcher.overlay();
        self.emit_overlay_event(OverlayIpcEvent::Update {
            query: overlay.query.clone(),
            selected_index: overlay.selected_index,
            entries: self.switcher.overlay_items(),
        });
    }

    fn handle_captured(&mut self, event: CapturedInputEvent) -> Result<(), String> {
        match event {
            CapturedInputEvent::MouseDelta { dx, dy } => {
                self.last_input_activity = Instant::now();
                if self.forwarding_active {
                    self.coalescer.push_delta(dx, dy);
                }
            }
            CapturedInputEvent::MouseButton { button, pressed } => {
                self.last_input_activity = Instant::now();
                if self.forwarding_active {
                    self.outbound_mouse_buttons.set_pressed(button, pressed);
                    let _ = self.pump.flush_now();
                    let _ = self
                        .session
                        .send_control(ControlMessage::MouseButton { button, pressed });
                } else if button == 1 && !pressed && self.drag_held {
                    self.end_drag();
                }
            }
            CapturedInputEvent::MouseWheel { delta_x, delta_y } => {
                self.last_input_activity = Instant::now();
                if self.forwarding_active {
                    let _ = self.pump.flush_now();
                    let _ = self
                        .session
                        .send_control(ControlMessage::MouseWheel { delta_x, delta_y });
                }
            }
            CapturedInputEvent::Key {
                scan_code,
                virtual_key,
                pressed,
            } => {
                self.last_input_activity = Instant::now();
                if let Some(mod_key) = vk_to_modifier(virtual_key) {
                    self.outbound_modifiers.set_pressed(mod_key, pressed);
                }
                if self.forwarding_active {
                    let _ = self.pump.flush_now();
                    let _ = self.session.send_control(ControlMessage::KeyEvent {
                        scan_code,
                        virtual_key,
                        pressed,
                    });
                }
            }
            CapturedInputEvent::PanicReclaim => {
                tracing::warn!("panic reclaim chord triggered; returning input focus to local PC");
                self.panic_reclaim();
            }
            CapturedInputEvent::SwitchPc => {
                self.last_input_activity = Instant::now();
                self.switch_pc();
            }
            CapturedInputEvent::ToggleCursorLock => {
                self.last_input_activity = Instant::now();
                self.set_cursor_locked(!self.cursor_locked);
            }
            CapturedInputEvent::TurnLost => {
                if self.forwarding_active && !self.seat.as_ref().is_some_and(Seat::has_turn) {
                    self.set_forwarding_active(false);
                }
            }
            CapturedInputEvent::OverlayTrigger => {
                self.last_input_activity = Instant::now();
                if self.forwarding_active {
                    self.release_remote_modifiers_only();
                }
                // Cancel local OS menu-bar activation so releasing Alt leaves apps clean.
                let _ = self.emulation.emit(EmulatedInputEvent::Key {
                    scan_code: 0,
                    virtual_key: 0xE8,
                    pressed: true,
                });
                let _ = self.emulation.emit(EmulatedInputEvent::Key {
                    scan_code: 0,
                    virtual_key: 0xE8,
                    pressed: false,
                });
                if !self.switcher.has_local_windows() {
                    let _ = self.sync_local_windows();
                }
                self.switcher.open_overlay();
                self.capture.set_overlay_active(true);
                let overlay = self.switcher.overlay();
                self.emit_overlay_event(OverlayIpcEvent::Show {
                    query: overlay.query.clone(),
                    selected_index: overlay.selected_index,
                    entries: self.switcher.overlay_items(),
                });
            }
            CapturedInputEvent::OverlayNavigate { backward } => {
                self.switcher.navigate_overlay(backward);
                self.emit_overlay_update();
            }
            CapturedInputEvent::OverlayQueryChar(ch) => {
                self.switcher.push_overlay_char(ch);
                self.emit_overlay_update();
            }
            CapturedInputEvent::OverlayBackspace => {
                self.switcher.backspace_overlay();
                self.emit_overlay_update();
            }
            CapturedInputEvent::OverlayCommit => {
                self.capture.set_overlay_active(false);
                self.emit_overlay_event(OverlayIpcEvent::Hide);
                if let Some(target) = self.switcher.commit_overlay() {
                    if target.peer_id == self.switcher.local_peer_id() {
                        self.maybe_exit_viewer_fullscreen_for_local_window(target.window_id);
                        let was_remote = self.forwarding_active;
                        self.edge_detector.mark_returned();
                        self.set_forwarding_active(false);
                        let (outcome, center) =
                            self.switcher.focus_local(target.window_id, was_remote);
                        if outcome == FocusOutcome::ElevatedDenied {
                            tracing::warn!(
                                app = %target.app_name,
                                "UIPI blocked focus escalation to elevated local window; run yestkvm as Administrator for UIPI control"
                            );
                        }
                        if was_remote
                            && let Some((cx, cy)) =
                                center.or_else(|| self.topology.primary_center(target.peer_id))
                        {
                            let _ = self
                                .emulation
                                .emit(EmulatedInputEvent::MouseMoveAbs { x: cx, y: cy });
                        }
                    } else {
                        let _ = self.pump.flush_now();
                        self.edge_detector.mark_returned();
                        self.park_local_cursor();
                        let _ = self.session.send_control(ControlMessage::FocusWindowReq {
                            window_id: target.window_id,
                            warp_cursor: true,
                        });
                        self.set_forwarding_active(true);
                    }
                }
            }
            CapturedInputEvent::OverlayCancel => {
                self.switcher.cancel_overlay();
                self.capture.set_overlay_active(false);
                self.emit_overlay_event(OverlayIpcEvent::Hide);
            }
        }
        Ok(())
    }

    fn handle_remote_control(&mut self, msg: ControlMessage) -> Result<(), String> {
        match msg {
            ControlMessage::KeyEvent {
                scan_code,
                virtual_key,
                pressed,
            } => {
                self.last_input_activity = Instant::now();
                if self.relay(CapturedInputEvent::Key {
                    scan_code,
                    virtual_key,
                    pressed,
                }) {
                    return Ok(());
                }
                if let Some(mod_key) = vk_to_modifier(virtual_key) {
                    self.inbound_modifiers.set_pressed(mod_key, pressed);
                }
                if let Err(err) = self.emulation.emit(EmulatedInputEvent::Key {
                    scan_code,
                    virtual_key,
                    pressed,
                }) {
                    tracing::warn!(%err, virtual_key, "SendInput key skipped (UIPI or desktop state)");
                }
            }
            ControlMessage::MouseButton { button, pressed } => {
                self.last_input_activity = Instant::now();
                if self.relay(CapturedInputEvent::MouseButton { button, pressed }) {
                    return Ok(());
                }
                self.inbound_mouse_buttons.set_pressed(button, pressed);
                if button == 1 && !pressed {
                    self.end_drag();
                }
                if let Err(err) = self
                    .emulation
                    .emit(EmulatedInputEvent::MouseButton { button, pressed })
                {
                    tracing::warn!(%err, button, "SendInput mouse button skipped (UIPI or desktop state)");
                }
            }
            ControlMessage::MouseWheel { delta_x, delta_y } => {
                self.last_input_activity = Instant::now();
                if self.relay(CapturedInputEvent::MouseWheel { delta_x, delta_y }) {
                    return Ok(());
                }
                if let Err(err) = self
                    .emulation
                    .emit(EmulatedInputEvent::MouseWheel { delta_x, delta_y })
                {
                    tracing::warn!(%err, "SendInput mouse wheel skipped (UIPI or desktop state)");
                }
            }
            ControlMessage::ScreenEdgeEnter { x, y } => {
                self.last_input_activity = Instant::now();
                if let Err(err) = self
                    .emulation
                    .emit(EmulatedInputEvent::MouseMoveAbs { x, y })
                {
                    tracing::warn!(%err, "warp cursor on screen edge enter skipped (UIPI)");
                }
                self.controlled_by_peer();
                self.drag_held = true;
            }
            ControlMessage::SwitchEnter => {
                self.last_input_activity = Instant::now();
                self.controlled_by_peer();
                self.restore_cursor();
            }
            ControlMessage::ScreenEdgeLeave => {
                self.end_relay();
                self.remote_controlling_us = false;
                self.returned_cursor = false;
                self.entered_at = None;
                self.release_local_inbound_modifiers();
                const WAY_ROUND: Duration = Duration::from_secs(1);
                if self
                    .came_home
                    .take()
                    .is_none_or(|t| t.elapsed() > WAY_ROUND)
                {
                    self.park_local_cursor();
                }
            }
            ControlMessage::ScreenEdgeReturn { edge: _, x, y } => {
                self.drag_held = self.outbound_mouse_buttons.any_pressed();
                self.set_forwarding_active(false);
                self.remote_controlling_us = false;
                self.entered_at = None;
                self.edge_detector.mark_returned();
                if let Err(err) = self
                    .emulation
                    .emit(EmulatedInputEvent::MouseMoveAbs { x, y })
                {
                    tracing::warn!(%err, "warp cursor on screen edge return skipped (UIPI)");
                }
            }
            ControlMessage::MonitorTopologySync { peer_id, monitors } => {
                let effective_peer = if peer_id == PeerId::from_bytes([0u8; 32]) {
                    self.session.peer_id()
                } else {
                    peer_id
                };
                self.topology.set_peer_monitors(effective_peer, monitors);
                self.refresh_dpi_scaler();
            }
            ControlMessage::MonitorLinkSync { link } => {
                let reciprocal = MonitorLink {
                    source_peer: link.target_peer,
                    source_monitor_id: link.target_monitor_id.clone(),
                    source_edge: link.source_edge.opposite(),
                    target_peer: link.source_peer,
                    target_monitor_id: link.source_monitor_id.clone(),
                };
                self.topology.add_link(link);
                self.topology.add_link(reciprocal);
            }
            ControlMessage::FileRead {
                req_id,
                transfer_id,
                index,
                offset,
                len,
            } => match &self.file_server {
                Some(server)
                    if self.options.drag_files || self.clipboard_engine.sends(MIME_FILES) =>
                {
                    server.read(req_id, transfer_id, index, offset, len);
                }
                _ => {
                    let _ = self.session.send_control(ControlMessage::FileError {
                        req_id,
                        message: "clipboard sync is off on the other PC".into(),
                    });
                }
            },
            msg @ (ControlMessage::FileData { .. } | ControlMessage::FileError { .. }) => {
                if let Some(fetcher) = &self.file_fetcher {
                    fetcher.deliver(msg);
                }
            }
            msg @ (ControlMessage::ClipboardOffer { .. }
            | ControlMessage::ClipboardChunk { .. }) => {
                if let Err(err) = self
                    .clipboard_engine
                    .handle_remote_message(&msg, self.clipboard_provider.as_ref())
                {
                    tracing::warn!(%err, "failed applying remote clipboard message");
                }
                self.drag_peer_files();
            }
            ControlMessage::WindowListSnapshot { peer_id, windows } => {
                let effective_peer = if peer_id == kvm_core::PeerId::from_bytes([0u8; 32]) {
                    self.session.peer_id()
                } else {
                    peer_id
                };
                let normalized: Vec<_> = windows
                    .into_iter()
                    .map(|mut w| {
                        w.peer_id = effective_peer;
                        w
                    })
                    .collect();
                for req in self
                    .switcher
                    .apply_remote_snapshot(effective_peer, normalized)
                {
                    let _ = self.session.send_control(req);
                }
            }
            ControlMessage::IconRequest { hash } => {
                for chunk in self.switcher.handle_icon_request(hash) {
                    let _ = self.session.send_control(chunk);
                }
            }
            ControlMessage::IconChunk {
                hash,
                offset,
                total_len,
                data,
            } => {
                if let Some((width, height, rgba)) = self
                    .switcher
                    .handle_icon_chunk(hash, offset, total_len, data)
                {
                    self.emit_overlay_event(OverlayIpcEvent::IconLoaded {
                        hash,
                        width,
                        height,
                        rgba,
                    });
                }
            }
            ControlMessage::FocusWindowReq {
                window_id,
                warp_cursor,
            } => {
                let outcome = self.take_focus_from_peer(window_id, warp_cursor);
                let _ = self
                    .session
                    .send_control(ControlMessage::FocusWindowResp { window_id, outcome });
            }
            ControlMessage::FocusWindowResp { window_id, outcome } => {
                if outcome == FocusOutcome::ElevatedDenied {
                    tracing::warn!(
                        ?window_id,
                        "remote target reported UIPI ElevatedDenied when focusing Admin window"
                    );
                } else {
                    tracing::debug!(?window_id, ?outcome, "remote focus handoff complete");
                }
            }
            msg @ (ControlMessage::DirectLinkCapabilitySync { .. }
            | ControlMessage::DirectLinkOffer { .. }
            | ControlMessage::DirectLinkAnswer { .. }
            | ControlMessage::DirectLinkTeardown
            | ControlMessage::SessionEnd) => {
                self.ended_by_peer |= msg == ControlMessage::SessionEnd;
                if let Some(tx) = &self.p2p_ev_tx {
                    let _ = tx.try_send(msg);
                }
            }
            msg @ (ControlMessage::WindowStreamOffer { .. }
            | ControlMessage::WindowStreamAnswer { .. }
            | ControlMessage::WindowStreamStop { .. }
            | ControlMessage::WindowStreamCursor { .. }
            | ControlMessage::WindowStreamKeyframeReq { .. }
            | ControlMessage::WindowStreamQuality { .. }
            | ControlMessage::WindowStreamToggle { .. }
            | ControlMessage::WindowStreamRequest { .. }
            | ControlMessage::WindowStreamDeclined { .. }) => {
                if let Some(tx) = &self.stream_ev_tx {
                    let _ = tx.try_send(msg);
                }
            }
            ControlMessage::WindowStreamInput { stream_id, event } => {
                if let Some(target) = self.outbound_streams.get(&stream_id).cloned() {
                    self.last_stream_input = Some(Instant::now());
                    if matches!(event, StreamInputEvent::MouseMoveAbs { .. }) {
                        self.pointed_stream = Some(stream_id);
                    }
                    if let StreamInputEvent::Resize { width, height } = event {
                        let size = (width.min(16_384) as i32, height.min(16_384) as i32);
                        self.viewer_sizes.insert(stream_id, (size, false));
                    }
                    self.handle_window_stream_input(&target, event);
                }
            }
            msg @ (ControlMessage::SoundRequest { .. }
            | ControlMessage::SoundData { .. }
            | ControlMessage::SoundError { .. }
            | ControlMessage::MicData { .. }
            | ControlMessage::MicStop
            | ControlMessage::MicError { .. }
            | ControlMessage::GamepadState { .. }
            | ControlMessage::GamepadError { .. }) => {
                if let Some(tx) = &self.device_ev_tx {
                    let _ = tx.try_send(msg);
                }
            }
            ControlMessage::WindowDelta { .. }
            | ControlMessage::Heartbeat { .. }
            | ControlMessage::Ping { .. }
            | ControlMessage::Pong { .. } => {}
        }
        Ok(())
    }

    fn handle_window_stream_input(&mut self, target: &StreamTarget, event: StreamInputEvent) {
        self.last_input_activity = Instant::now();
        if matches!(
            event,
            StreamInputEvent::MouseMoveAbs { .. }
                | StreamInputEvent::MouseDelta { .. }
                | StreamInputEvent::MouseButton { .. }
                | StreamInputEvent::MouseWheel { .. }
        ) {
            self.last_viewer_mouse = Some(self.last_input_activity);
        }
        let needs_focus = matches!(
            event,
            StreamInputEvent::FocusRequest
                | StreamInputEvent::MouseButton { pressed: true, .. }
                | StreamInputEvent::MouseWheel { .. }
                | StreamInputEvent::KeyEvent { pressed: true, .. }
        );
        if needs_focus
            && let StreamTarget::Window(win_id) = target
            && !self.switcher.is_foreground_window(*win_id)
        {
            let _ = self.switcher.focus_local(*win_id, false);
        }

        match event {
            StreamInputEvent::FocusRequest => {}
            StreamInputEvent::MouseMoveAbs { u_norm, v_norm } => {
                let rect = match target {
                    StreamTarget::Window(win_id) => self
                        .switcher
                        .window_capture_rect(*win_id)
                        .or_else(|| self.switcher.window_client_rect(*win_id)),
                    StreamTarget::Display {
                        rect_x,
                        rect_y,
                        rect_w,
                        rect_h,
                        ..
                    } => {
                        (*rect_w > 0 && *rect_h > 0).then_some((*rect_x, *rect_y, *rect_w, *rect_h))
                    }
                };
                if let Some((cx, cy, cw, ch)) = rect {
                    let span_x = f64::from((cw - 1).max(0));
                    let span_y = f64::from((ch - 1).max(0));
                    let x = cx + ((f64::from(u_norm) / 65535.0) * span_x).round() as i32;
                    let y = cy + ((f64::from(v_norm) / 65535.0) * span_y).round() as i32;
                    let _ = self
                        .emulation
                        .emit(EmulatedInputEvent::MouseMoveAbs { x, y });
                }
            }
            StreamInputEvent::MouseDelta { dx, dy } => {
                let _ = self
                    .emulation
                    .emit(EmulatedInputEvent::MouseMoveDelta { dx, dy });
            }
            StreamInputEvent::ReleaseAll => self.release_stream_input(),
            StreamInputEvent::Resize { width, height } => {
                if let StreamTarget::Window(id) = target {
                    let size = (width.min(16_384) as i32, height.min(16_384) as i32);
                    kvm_stream::resize_parked_window(id.0, size, &self.virtual_rects);
                }
            }
            StreamInputEvent::MouseButton { button, pressed } => {
                self.inbound_mouse_buttons.set_pressed(button, pressed);
                let _ = self
                    .emulation
                    .emit(EmulatedInputEvent::MouseButton { button, pressed });
            }
            StreamInputEvent::MouseWheel { delta_x, delta_y } => {
                let _ = self
                    .emulation
                    .emit(EmulatedInputEvent::MouseWheel { delta_x, delta_y });
            }
            StreamInputEvent::KeyEvent {
                scan_code,
                virtual_key,
                pressed,
            } => {
                if let Some(mod_key) = vk_to_modifier(virtual_key) {
                    self.inbound_modifiers.set_pressed(mod_key, pressed);
                } else {
                    self.stream_keys.retain(|k| *k != (scan_code, virtual_key));
                    if pressed {
                        self.stream_keys.push((scan_code, virtual_key));
                    }
                }
                let _ = self.emulation.emit(EmulatedInputEvent::Key {
                    scan_code,
                    virtual_key,
                    pressed,
                });
            }
        }
    }

    fn release_remote_modifiers_only(&mut self) {
        let held = self.outbound_modifiers.drain_all_held();
        for key in held {
            let vk = modifier_to_vk(key);
            let _ = self.session.send_control(ControlMessage::KeyEvent {
                scan_code: 0,
                virtual_key: vk,
                pressed: false,
            });
        }
    }

    fn release_remote_mouse_buttons_only(&mut self) {
        for button in self.outbound_mouse_buttons.drain_all_held() {
            let _ = self.session.send_control(ControlMessage::MouseButton {
                button,
                pressed: false,
            });
        }
    }

    fn release_remote_modifiers_and_leave(&mut self) {
        self.release_remote_modifiers_only();
        self.release_remote_mouse_buttons_only();
        let _ = self.session.send_control(ControlMessage::ScreenEdgeLeave);
    }

    fn release_local_inbound_modifiers(&mut self) {
        // Letting go of the button below would drop them.
        self.stop_dragging_peer_files();
        let held = self.inbound_modifiers.drain_all_held();
        if !held.is_empty()
            && let Err(e) = self.emulation.release_modifiers(&held)
        {
            tracing::error!("failed releasing held modifiers on disconnect: {e}");
        }
        for button in self.inbound_mouse_buttons.drain_all_held() {
            if let Err(e) = self.emulation.emit(EmulatedInputEvent::MouseButton {
                button,
                pressed: false,
            }) {
                tracing::error!(
                    button,
                    "failed releasing held mouse button on disconnect: {e}"
                );
            }
        }
    }
}

impl Drop for SessionCoordinator {
    fn drop(&mut self) {
        self.pump_stop.store(true, Ordering::Release);
        if let Some(handle) = self.pump_handle.take() {
            handle.abort();
        }
        self.end_relay();
        let _ = self.capture.stop();
        self.release_local_inbound_modifiers();
    }
}

const fn modifier_to_vk(key: ModifierKey) -> u32 {
    match key {
        ModifierKey::LeftAlt => kvm_input_capture::logic::VK_LMENU,
        ModifierKey::RightAlt => kvm_input_capture::logic::VK_RMENU,
        ModifierKey::LeftCtrl => kvm_input_capture::logic::VK_LCONTROL,
        ModifierKey::RightCtrl => kvm_input_capture::logic::VK_RCONTROL,
        ModifierKey::LeftShift => kvm_input_capture::logic::VK_LSHIFT,
        ModifierKey::RightShift => kvm_input_capture::logic::VK_RSHIFT,
        ModifierKey::LeftMeta => kvm_input_capture::logic::VK_LWIN,
        ModifierKey::RightMeta => kvm_input_capture::logic::VK_RWIN,
    }
}
