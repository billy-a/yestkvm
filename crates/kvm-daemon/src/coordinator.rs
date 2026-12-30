use crate::clipboard::{ClipboardProvider, ClipboardSyncEngine, MockClipboardProvider};
use crate::clipboard_files::{FileFetcher, FileServer, MIME_FILES};
use crate::held_up::step;
use crate::window_moves::in_background;
use crate::window_sync::UnifiedSwitcherEngine;
use kvm_core::{
    DisplayOutputInfo, DpiDeltaScaler, DpiScale, EdgeDetector, EdgeTransition,
    LockFreeDeltaCoalescer, ModifierKey, ModifierState, MonitorLink, MonitorRect, MonitorTopology,
    MouseButtonState, NetworkQuality, Options, PeerId, PeerProblem, ScreenEdge, StreamCursor,
    StreamInputEvent, StreamTarget, WindowId,
};
use kvm_input_capture::hub::{Seat, SharedCursor};
use kvm_input_capture::logic::vk_to_modifier;
use kvm_input_capture::{CaptureConfig, CapturedInputEvent, InputCapture};
use kvm_input_emulation::{EmulatedInputEvent, EmulationError, InputEmulation};
use kvm_ipc::{DiagnosticsSnapshot, OverlayIpcEvent};
use kvm_proto::{
    CoalescerPump, ControlMessage, FocusOutcome, HybridSession, SessionEvent, TransportSession,
};
use kvm_stream::ScreenRect;
use kvm_window_mgr::WindowManager;
use kvm_window_mgr::mock::MockWindowManager;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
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
    options: Options,
    /// Corner where the cursor waits while the other PC has the mouse.
    parked: Option<(i32, i32)>,
    cursor: SharedCursor,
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
    /// Movement from the peer while the mouse is not here, and when the last of it came.
    early_movement: Option<(Instant, (i32, i32))>,
    ended_by_peer: bool,
    /// Windows shows its lock screen or an administrator prompt, here or on the peer.
    input_blocked: bool,
    peer_blocked: bool,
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
    /// Display scale the peer wants for the apps on the virtual monitor.
    app_scale: Option<u32>,
    /// Streamed windows on a real monitor that got the size of the viewer.
    resized: HashMap<WindowId, kvm_stream::ResizedWindow>,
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
    /// The last movement seen there and when.
    last_visible_step: Option<(Instant, (i32, i32))>,
    landing: Option<Landing>,
    /// Movement by the peer that may have led back over the edge. It could not be checked yet,
    /// because it waits behind a click.
    unchecked_step: Option<(i32, i32)>,
    /// How far the hand of the peer moved to the left and to the right since the mouse came in.
    visit: (i32, i32),
    last_hidden_cursor: Option<(i32, i32)>,
    last_viewer_mouse: Option<Instant>,
    /// Last input the peer sent to one of the apps streamed from here.
    last_stream_input: Option<Instant>,
    /// The streamed app that was last brought to the front for the peer, and when that was done.
    last_stream_focus: Arc<Mutex<Option<(WindowId, Instant)>>>,
}

/// Moving the cursor there and reading it back can differ by a pixel or two.
const ROUNDING_PX: i32 = 2;

/// The cursor of this PC on its way from where it waited, because the mouse came back.
struct Landing {
    waited: (i32, i32),
    to: (i32, i32),
    since: Instant,
    looked: bool,
}

const fn near(a: (i32, i32), b: (i32, i32), px: i32) -> bool {
    (a.0 - b.0).abs() <= px && (a.1 - b.1).abs() <= px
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
        let cursor = seat.as_ref().map(Seat::cursor).unwrap_or_default();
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
            options: Options::default(),
            parked: None,
            cursor,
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
            early_movement: None,
            ended_by_peer: false,
            input_blocked: false,
            peer_blocked: false,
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
            app_scale: None,
            resized: HashMap::new(),
            stream_keys: Vec::new(),
            viewer_return_tx: None,
            drag_held: false,
            pointed_stream: None,
            sent_cursor: None,
            virtual_rects: Vec::new(),
            last_visible_cursor: None,
            last_visible_step: None,
            landing: None,
            unchecked_step: None,
            visit: (0, 0),
            last_hidden_cursor: None,
            last_viewer_mouse: None,
            last_stream_input: None,
            last_stream_focus: Arc::default(),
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
                self.come_home();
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
        if let Some(target) = self.outbound_streams.remove(&stream_id) {
            if let StreamTarget::Window(window) = target
                && let Some(resized) = self.take_resized(window)
            {
                in_background(move || kvm_stream::undo_resize(window.0, resized));
            }
            self.hide_streamed_sources();
            self.release_stream_input();
        }
    }

    /// Gives a window on a real monitor the size it had before it was streamed.
    pub fn take_resized(&mut self, window: WindowId) -> Option<kvm_stream::ResizedWindow> {
        self.resized.remove(&window)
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
        for (window, resized) in self.resized.drain() {
            in_background(move || kvm_stream::undo_resize(window.0, resized));
        }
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
        if self.forwarding_active != active {
            tracing::info!(cursor = ?self.switcher.cursor_pos(), on_other_pc = active, "mouse");
        }
        if self.forwarding_active && !active {
            self.release_remote_modifiers_and_leave();
            self.wait_at(None);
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
        if let Some(centre) = self.topology.primary_center(self.switcher.local_peer_id()) {
            let _ = self.land_cursor(centre);
        }
        self.set_forwarding_active(false);
        self.remote_controlling_us = false;
        self.entered_at = None;
    }

    /// The cursor waits at `place` for the mouse to come back, or is in use again.
    fn wait_at(&mut self, place: Option<(i32, i32)>) {
        self.parked = place;
        step("hiding the cursor");
        // Before the cursor gets there, or it would show up at the edge for a moment.
        self.switcher.cover_cursor(place);
        step("after hiding the cursor");
    }

    fn park_local_cursor(&mut self) {
        if self.parked.is_none() {
            // With another PC in between it is still parked from before.
            if !self.away_with_another() {
                self.cursor.lock().expect("cursor poisoned").home = self
                    .switcher
                    .cursor_pos()
                    .filter(|(x, y)| !self.on_virtual_monitor(*x, *y));
            }
        }
        self.wait_at(self.topology.park_place(self.switcher.local_peer_id()));
        self.cursor.lock().expect("cursor poisoned").waits_at = self.parked;
        if let Some((px, py)) = self.parked {
            step("parking the cursor");
            let _ = self
                .emulation
                .emit(EmulatedInputEvent::MouseMoveAbs { x: px, y: py });
            step("after parking the cursor");
        }
    }

    /// The monitors of this PC changed. Windows moves the cursor when that happens.
    pub fn note_display_change(&mut self) {
        self.displays_changed = Some(Instant::now());
    }

    /// Puts the cursor back where it waits when Windows moved it while the other PC has the
    /// mouse. Turning off the virtual monitor leaves it in the middle of the screen, where it
    /// looks like a second cursor that is stuck.
    pub fn keep_cursor_parked(&mut self) {
        const SETTLE: Duration = Duration::from_secs(3);
        let Some((px, py)) = self.parked else { return };
        let Some((x, y)) = self.settled_cursor() else {
            return;
        };
        // A viewer on the other PC moves this cursor to use a streamed app.
        let viewer_uses_it = self
            .pointed_stream
            .is_some_and(|id| self.outbound_streams.contains_key(&id));
        if viewer_uses_it {
            return;
        }
        if near((px, py), (x, y), ROUNDING_PX) {
            // Something else may have come to the front there.
            self.switcher.cover_cursor(self.parked);
            return;
        }
        let centred = self
            .topology
            .primary_center(self.switcher.local_peer_id())
            .is_some_and(|centre| near(centre, (x, y), ROUNDING_PX));
        let displays_changed = self
            .displays_changed
            .is_some_and(|at| at.elapsed() < SETTLE);
        if self.forwarding_active || (centred && displays_changed) {
            tracing::info!(x, y, "the waiting cursor was moved, parking it again");
            self.park_local_cursor();
        } else if !centred {
            // In the centre it may be Windows, whose word about the monitors comes later.
            // Someone is using the mouse of this PC.
            self.wait_at(None);
        }
    }

    /// Takes the mouse and keyboard back from the other PC.
    fn come_home(&mut self) {
        self.edge_detector.mark_returned();
        self.restore_cursor();
        self.set_forwarding_active(false);
    }

    /// Why the mouse can't go to the peer now.
    pub fn peer_problem(&self) -> Option<PeerProblem> {
        const SILENCE: Duration = Duration::from_secs(2);
        if self.peer_blocked {
            Some(PeerProblem::Blocked)
        } else if self.session.silent_for() >= SILENCE {
            Some(PeerProblem::Silent)
        } else {
            None
        }
    }

    /// Keeps the mouse off a PC where it would be stuck: one that shows its lock screen or an
    /// administrator prompt, and one that no longer answers. To be called often.
    pub fn leave_unusable_pc(&mut self) {
        let blocked = self.switcher.input_blocked();
        if blocked != self.input_blocked {
            self.input_blocked = blocked;
            tracing::info!(blocked, "lock screen or administrator prompt");
            let _ = self
                .session
                .send_control(ControlMessage::InputBlocked { blocked });
            if blocked && self.remote_controlling_us {
                self.send_mouse_back();
            }
        }
        // Windows takes the mouse and keyboard to its own prompt here, without telling that keys
        // were let go.
        if self.forwarding_active && (blocked || self.peer_problem().is_some()) {
            tracing::info!(problem = ?self.peer_problem(), "the mouse comes back");
            self.come_home();
        }
    }

    /// Someone used the mouse or keyboard of this PC a moment ago. Windows does not see that while
    /// they are on the peer, and the peer may be shown here without being touched.
    pub fn keep_awake(&self, peer_too: bool) {
        if self.forwarding_active {
            self.switcher.stay_awake(true);
        }
        if peer_too || self.forwarding_active {
            let _ = self.session.send_control(ControlMessage::StayAwake);
        }
    }

    fn send_mouse_back(&mut self) {
        let (local, peer) = (self.switcher.local_peer_id(), self.session.peer_id());
        let to_peer = |l: &&MonitorLink| l.source_peer == local && l.target_peer == peer;
        let link = self.topology.links().iter().find(to_peer).cloned();
        let way = link.and_then(|link| {
            // The cursor can't be read on the lock screen.
            let (x, y) = self
                .last_visible_cursor
                .or_else(|| self.topology.primary_center(local))?;
            let place = self.topology.resolve_edge_crossing_inset(
                local,
                &link.source_monitor_id,
                link.source_edge,
                x,
                y,
                6,
            )?;
            Some((link.source_edge, place))
        });
        match way {
            Some((edge, place)) => self.return_cursor(edge, &place),
            None => {
                // The PCs have no edge in common yet, so the shortcut brought it here.
                self.remote_controlling_us = false;
                self.release_local_inbound_modifiers();
                let (x, y) = self.topology.primary_center(peer).unwrap_or_default();
                let _ = self.session.send_control(ControlMessage::ScreenEdgeReturn {
                    edge: ScreenEdge::Left,
                    x,
                    y,
                });
            }
        }
    }

    /// Moves the mouse and keyboard to the other PC, or back when they are there.
    pub fn switch_pc(&mut self) {
        if self.forwarding_active {
            self.come_home();
            return;
        }
        if self.cursor_locked || self.peer_problem().is_some() {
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

    /// Sends the cursor of this PC from where it waited to `to`. Do this before
    /// `set_forwarding_active(false)`. Windows works out where a movement of the hand leads before
    /// it asks our hook, so one that is let through too early takes the cursor back to where it
    /// waited, on the other side of the screen.
    fn land_cursor(&mut self, to: (i32, i32)) -> Result<(), EmulationError> {
        let (x, y) = to;
        let waited = self.parked.or_else(|| {
            let cursor = self.cursor.lock().expect("cursor poisoned");
            cursor.waits_at
        });
        self.landing = waited.map(|waited| Landing {
            waited,
            to,
            since: Instant::now(),
            looked: false,
        });
        self.emulation
            .emit(EmulatedInputEvent::MouseMoveAbs { x, y })
    }

    /// Whether the cursor is back where it waited although it was just sent away from there. It is
    /// sent once more then.
    fn landed_wrong(&mut self, cursor: (i32, i32)) -> bool {
        // No hand moves the cursor as far as `APART` in this time.
        const WATCH: Duration = Duration::from_millis(100);
        const APART: i32 = 1200;
        const REACH: i32 = 300;
        let Some(landing) = self.landing.take() else {
            return false;
        };
        let (x, y) = landing.to;
        let in_time = !landing.looked || landing.since.elapsed() <= WATCH;
        if !in_time || near(landing.waited, landing.to, APART) {
            return false;
        }
        let back = near(landing.waited, cursor, REACH);
        // Anywhere else the hand is moving it already.
        if back || near(landing.to, cursor, REACH) {
            self.landing = Some(Landing {
                looked: true,
                ..landing
            });
        }
        if back {
            tracing::warn!(?cursor, to = ?(x, y), "the cursor went back to where it waited, sending it again");
            let _ = self
                .emulation
                .emit(EmulatedInputEvent::MouseMoveAbs { x, y });
        }
        back
    }

    /// Puts the cursor where it was before the other PC got the mouse.
    fn restore_cursor(&mut self) {
        let local = self.switcher.local_peer_id();
        let mut cursor = self.cursor.lock().expect("cursor poisoned");
        let home = cursor.home.take();
        let place = home.or_else(|| self.topology.primary_center(local));
        drop(cursor);
        if let Some(place) = place {
            let _ = self.land_cursor(place);
        }
        // It may have crossed there, and must not do so again by itself.
        self.cursor.lock().expect("cursor poisoned").waits_at = place;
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
        let reciprocal = self.topology.move_link(link);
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
        step("the window list");
        let snapshot = self.switcher.refresh_local_windows()?;
        let _ = self.session.send_control(snapshot);
        Ok(())
    }

    /// Looks at the monitors of this PC and tells the peer. Waits when Windows is changing them.
    pub fn sync_local_monitors(&mut self) -> Result<(), String> {
        let monitors = self.switcher.list_local_monitors()?;
        self.set_local_monitors(monitors, &kvm_stream::probe_display_outputs());
        Ok(())
    }

    /// Takes over the monitors of this PC and tells the peer.
    pub fn set_local_monitors(
        &mut self,
        mut monitors: Vec<MonitorRect>,
        outputs: &[DisplayOutputInfo],
    ) {
        // The virtual monitor belongs to the stream, not to the KVM edge layout.
        let virtual_outputs: Vec<_> = outputs.iter().filter(|o| o.is_virtual).collect();
        self.set_virtual_rects(
            virtual_outputs
                .iter()
                .map(|o| (o.x, o.y, o.x + o.width, o.y + o.height))
                .collect(),
        );
        let is_virtual = |m: &MonitorRect| virtual_outputs.iter().any(|o| o.monitor_id == m.id);
        if monitors.iter().any(|m| !is_virtual(m)) {
            monitors.retain(|m| !is_virtual(m));
        }
        let local_peer = self.switcher.local_peer_id();
        self.topology
            .set_peer_monitors(local_peer, monitors.clone());
        self.refresh_dpi_scaler();
        let _ = self
            .session
            .send_control(ControlMessage::MonitorTopologySync {
                peer_id: local_peer,
                monitors,
            });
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

    /// The peer's mouse is on an app that is parked there. It uses the viewer for that, so not
    /// when that mouse is on this PC.
    fn peer_uses_virtual_monitor(&self) -> bool {
        const PEER_ACTIVE: Duration = Duration::from_millis(250);
        !self.remote_controlling_us
            && (self.inbound_mouse_buttons.any_pressed()
                || self
                    .last_viewer_mouse
                    .is_some_and(|t| t.elapsed() < PEER_ACTIVE))
    }

    /// Where the cursor would have stopped without the virtual monitor, which touches a corner of
    /// the screen. A fast move through that corner lands on it instead of at the edge.
    fn slipped_from(&self) -> Option<(i32, i32)> {
        const JUST_NOW: Duration = Duration::from_millis(100);
        let (at, step) = self.last_visible_step?;
        if self.last_hidden_cursor.is_some()
            || at.elapsed() > JUST_NOW
            || self.peer_uses_virtual_monitor()
        {
            return None;
        }
        self.topology.stop_at_edge(
            self.switcher.local_peer_id(),
            self.last_visible_cursor?,
            step,
        )
    }

    /// The peer clicking in a parked app moves this PC's cursor onto the virtual monitor. Bring it
    /// back once it moves without the peer's input, which means someone is using the mouse here.
    fn bring_cursor_back(&mut self, x: i32, y: i32) {
        let moved = self.last_hidden_cursor.replace((x, y)) != Some((x, y));
        if !moved || self.peer_uses_virtual_monitor() {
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

    /// Whether input for the mouse of this PC is still on its way.
    pub fn mouse_pending(&self) -> bool {
        self.emulation.mouse_pending()
    }

    /// Where the cursor is. `None` while it is still to be moved: it would be seen where it was,
    /// and then turn up at its new place as if a hand had moved it.
    fn settled_cursor(&self) -> Option<(i32, i32)> {
        if self.mouse_pending() {
            return None;
        }
        self.switcher.cursor_pos()
    }

    /// Looks at where the cursor is and lets it cross to the peer. To be called often.
    pub fn watch_cursor(&mut self) -> Option<(ScreenEdge, EdgeTransition)> {
        if let Some(step) = self.unchecked_step.take() {
            self.check_way_back(step);
        }
        let (x, y) = self.settled_cursor()?;
        step("the screen edge");
        self.process_local_cursor_pos(x, y)
    }

    /// Gives the mouse back when the peer's movement by `step` pushed it over the edge.
    fn check_way_back(&mut self, (dx, dy): (i32, i32)) {
        let too_early = self
            .entered_at
            .is_some_and(|t| t.elapsed() < self.return_grace);
        if !self.remote_controlling_us || self.inbound_mouse_buttons.any_pressed() || too_early {
            self.unchecked_step = None;
            return;
        }
        let before = self.unchecked_step.take().unwrap_or_default();
        let (dx, dy) = (dx.saturating_add(before.0), dy.saturating_add(before.1));
        if self.mouse_pending() {
            self.unchecked_step = Some((dx, dy));
            return;
        }
        if let Some((x, y)) = self.place_after((dx, dy))
            && let Some((edge, transition)) = self.edge_detector.check_return_edge(
                &self.topology,
                self.switcher.local_peer_id(),
                self.session.peer_id(),
                x,
                y,
                dx,
                dy,
            )
        {
            self.return_cursor(edge, &transition);
        }
    }

    /// Where the peer's movement by `step` took the cursor, or where it would be without the
    /// virtual monitor.
    fn place_after(&self, step: (i32, i32)) -> Option<(i32, i32)> {
        let (x, y) = self.settled_cursor()?;
        if !self.on_virtual_monitor(x, y) {
            return Some((x, y));
        }
        self.topology.stop_at_edge(
            self.switcher.local_peer_id(),
            self.last_visible_cursor?,
            step,
        )
    }

    /// Gives the cursor back to the peer that is controlling this PC.
    fn return_cursor(&mut self, edge: ScreenEdge, transition: &EdgeTransition) {
        let (x, y) = (transition.x, transition.y);
        let after = self.entered_at.map(|t| t.elapsed());
        let cursor = self.switcher.cursor_pos();
        tracing::info!(?cursor, moved = ?self.visit, ?after, ?edge, x, y, "mouse goes back");
        self.remote_controlling_us = false;
        self.entered_at = None;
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
            if maximized
                && !*was_maximized
                && kvm_stream::window_in_rects(window.0, &self.virtual_rects) == Some(true)
            {
                let _ = kvm_stream::resize_sent_window(window.0, *size, &self.virtual_rects, None);
            }
            *was_maximized = maximized;
        }
    }

    pub const fn app_scale(&self) -> Option<u32> {
        self.app_scale
    }

    /// Gives the apps on the virtual monitor the size of their viewers again. They change it
    /// themselves when the scale of that monitor changes.
    pub fn refit_sent_windows(&self) {
        for (stream_id, (size, _)) in &self.viewer_sizes {
            if let Some(StreamTarget::Window(window)) = self.outbound_streams.get(stream_id)
                && kvm_stream::window_in_rects(window.0, &self.virtual_rects) == Some(true)
            {
                let _ = kvm_stream::resize_sent_window(window.0, *size, &self.virtual_rects, None);
            }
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

    /// Evaluates cursor position for screen-edge transition to the connected remote peer. Use
    /// [`Self::watch_cursor`], which knows when that position can be trusted.
    pub fn process_local_cursor_pos(
        &mut self,
        mut cursor_x: i32,
        mut cursor_y: i32,
    ) -> Option<(ScreenEdge, EdgeTransition)> {
        // Hands are never quite still, so this far does not count as moving a waiting cursor.
        const WAITING_PX: i32 = 16;
        if self.away_with_another() || self.landed_wrong((cursor_x, cursor_y)) {
            return None;
        }
        if self.on_virtual_monitor(cursor_x, cursor_y) {
            if !self.is_main() {
                self.drag_edge_since = None;
                return None;
            }
            let Some((x, y)) = self.slipped_from() else {
                self.drag_edge_since = None;
                self.bring_cursor_back(cursor_x, cursor_y);
                return None;
            };
            (cursor_x, cursor_y) = (x, y);
            let _ = self
                .emulation
                .emit(EmulatedInputEvent::MouseMoveAbs { x, y });
        }
        self.last_hidden_cursor = None;
        // The edge where the cursor waits can lead to another PC. It only goes there when someone
        // moves it. At the start it may still wait there from the last connection.
        let mut waits_at = self.cursor.lock().expect("cursor poisoned").waits_at;
        if self.last_visible_cursor.is_none() {
            waits_at = waits_at.or_else(|| self.topology.park_place(self.switcher.local_peer_id()));
        }
        if let Some(at) = waits_at {
            if near(at, (cursor_x, cursor_y), WAITING_PX) {
                self.edge_detector.mark_returned();
            } else {
                self.cursor.lock().expect("cursor poisoned").waits_at = None;
            }
        }
        if let Some((x, y)) = self.last_visible_cursor.replace((cursor_x, cursor_y))
            && (x, y) != (cursor_x, cursor_y)
        {
            self.last_visible_step = Some((Instant::now(), (cursor_x - x, cursor_y - y)));
        }
        if self.forwarding_active || self.extended_display_active || self.cursor_locked {
            self.drag_edge_since = None;
            return None;
        }
        if let Some(window) = self.dragged_window() {
            return self.process_window_drag(window, cursor_x, cursor_y);
        }
        // The peer's own movement decides when it goes back; see `check_return_edge`.
        if self.remote_controlling_us {
            self.drag_edge_since = None;
            return None;
        }
        let local_peer = self.switcher.local_peer_id();
        self.drag_edge_since = None;
        if self.switcher.any_mouse_button_held() || self.peer_problem().is_some() {
            return None;
        }
        let (edge, transition) =
            self.edge_detector
                .check_cursor(&self.topology, local_peer, cursor_x, cursor_y)?;
        if transition.target_peer != self.session.peer_id() {
            return None;
        }
        tracing::info!(cursor_x, cursor_y, ?edge, to = ?(transition.x, transition.y), "mouse crosses");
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
                let _ = self.land_cursor((cx, cy));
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

    /// Sends what was done in the window of an app that is streamed from the peer. While the mouse
    /// is on the other PC, only the waiting cursor of this one can be over that window.
    pub fn send_stream_input(&self, stream_id: u64, event: StreamInputEvent) {
        if self.forwarding_active && event.uses_mouse() {
            return;
        }
        let _ = self
            .session
            .send_control(ControlMessage::WindowStreamInput { stream_id, event });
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

    /// Movement can overtake the message that brings the mouse here, so it is kept for a moment.
    /// Movement can also arrive after the mouse has left. It must not move the waiting cursor: that
    /// could push it over an edge, and this PC would take over the peer with the peer's own mouse.
    fn keep_early_movement(&mut self, dx: i32, dy: i32) {
        let (x, y) = self.take_early_movement();
        let sum = (x.saturating_add(dx), y.saturating_add(dy));
        self.early_movement = Some((Instant::now(), sum));
    }

    fn take_early_movement(&mut self) -> (i32, i32) {
        const AHEAD: Duration = Duration::from_millis(100);
        self.early_movement
            .take()
            .filter(|(at, _)| at.elapsed() <= AHEAD)
            .map_or((0, 0), |(_, movement)| movement)
    }

    /// The peer's mouse and keyboard work on this PC from now on.
    fn controlled_by_peer(&mut self) {
        self.wait_at(None);
        self.forwarding_active = false;
        self.pump.set_paused(true);
        self.capture.set_forwarding_active(false);
        self.remote_controlling_us = true;
        self.relaying = false;
        self.came_home = None;
        if let Some(seat) = self.seat.as_ref().filter(|s| s.other_has_turn()) {
            seat.end_other_turn();
            self.came_home = Some(Instant::now());
        }
        self.entered_at = Some(Instant::now());
        self.unchecked_step = None;
        self.visit = (0, 0);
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
                step("input of this PC");
                match ev {
                    Ok(captured) => self.handle_captured(captured)?,
                    Err(_) => return Ok(Some("local input capture stopped".into())),
                }
                Ok(None)
            }
            Ok(icons) = self.switcher.fetched_icons().recv_async() => {
                step("icons");
                if let Some(snapshot) = self.switcher.apply_fetched_icons(icons) {
                    let _ = self.session.send_control(snapshot);
                    if self.switcher.overlay().active {
                        self.emit_overlay_update();
                    }
                }
                // A step is one event of the mouse, the keyboard or the peer.
                Box::pin(self.step()).await
            }
            net_ev = self.session.events().recv_async() => {
                step("movement from the other PC");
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
                        let raw_dx = acc_dx.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
                        let raw_dy = acc_dy.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
                        let relayed = self.relay(CapturedInputEvent::MouseDelta {
                            dx: raw_dx,
                            dy: raw_dy,
                        });
                        let (dx, dy) = if self.remote_controlling_us {
                            self.visit.0 = self.visit.0.saturating_add(raw_dx.min(0));
                            self.visit.1 = self.visit.1.saturating_add(raw_dx.max(0));
                            self.dpi_scaler.scale_delta(raw_dx, raw_dy)
                        } else {
                            self.keep_early_movement(raw_dx, raw_dy);
                            (0, 0)
                        };
                        if !relayed
                            && (dx != 0 || dy != 0)
                            && let Err(err) = self
                                .emulation
                                .emit(EmulatedInputEvent::MouseMoveDelta { dx, dy })
                        {
                            tracing::warn!(%err, "mouse delta skipped (UIPI or desktop state)");
                        }
                        if !relayed {
                            self.check_way_back((dx, dy));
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
                            let _ = self.land_cursor((cx, cy));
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
        step(name_of(&msg));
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
                    // Not which key: it may be part of a password.
                    tracing::warn!(%err, "SendInput key skipped (UIPI or desktop state)");
                }
            }
            ControlMessage::MouseButton { button, pressed } => {
                self.last_input_activity = Instant::now();
                if self.relay(CapturedInputEvent::MouseButton { button, pressed }) {
                    return Ok(());
                }
                if button == 1 && !pressed {
                    self.end_drag();
                }
                // Sent before the peer knew that it has its mouse back. The cursor only waits
                // here, and a press at the edge would even look like a window dragged over it.
                if !self.remote_controlling_us && !self.inbound_mouse_buttons.is_pressed(button) {
                    return Ok(());
                }
                self.inbound_mouse_buttons.set_pressed(button, pressed);
                if let Err(err) = self
                    .emulation
                    .emit(EmulatedInputEvent::MouseButton { button, pressed })
                {
                    tracing::warn!(%err, button, "SendInput mouse button skipped (UIPI or desktop state)");
                }
            }
            ControlMessage::MouseWheel { delta_x, delta_y } => {
                self.last_input_activity = Instant::now();
                if self.relay(CapturedInputEvent::MouseWheel { delta_x, delta_y })
                    || !self.remote_controlling_us
                {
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
                tracing::info!(x, y, "mouse of the other PC comes in");
                self.last_input_activity = Instant::now();
                if let Err(err) = self
                    .emulation
                    .emit(EmulatedInputEvent::MouseMoveAbs { x, y })
                {
                    tracing::warn!(%err, "warp cursor on screen edge enter skipped (UIPI)");
                }
                self.controlled_by_peer();
                let (dx, dy) = self.take_early_movement();
                let (dx, dy) = self.dpi_scaler.scale_delta(dx, dy);
                if (dx, dy) != (0, 0) {
                    let _ = self
                        .emulation
                        .emit(EmulatedInputEvent::MouseMoveDelta { dx, dy });
                }
                self.drag_held = true;
                if self.input_blocked {
                    self.send_mouse_back();
                }
            }
            ControlMessage::SwitchEnter => {
                self.last_input_activity = Instant::now();
                self.controlled_by_peer();
                self.restore_cursor();
                if self.input_blocked {
                    self.send_mouse_back();
                }
            }
            ControlMessage::ScreenEdgeLeave => {
                self.end_relay();
                self.early_movement = None;
                // When it had already handed the mouse back, the cursor waits or someone uses it.
                let was_here = std::mem::take(&mut self.remote_controlling_us);
                self.entered_at = None;
                self.release_local_inbound_modifiers();
                const WAY_ROUND: Duration = Duration::from_secs(1);
                let came_round = self
                    .came_home
                    .take()
                    .is_some_and(|t| t.elapsed() <= WAY_ROUND);
                if was_here && !came_round {
                    self.park_local_cursor();
                }
            }
            ControlMessage::ScreenEdgeReturn { edge, x, y } => {
                tracing::info!(?edge, x, y, "mouse handed back");
                self.drag_held = self.outbound_mouse_buttons.any_pressed();
                if let Err(err) = self.land_cursor((x, y)) {
                    tracing::warn!(%err, "warp cursor on screen edge return skipped (UIPI)");
                }
                self.set_forwarding_active(false);
                self.remote_controlling_us = false;
                self.entered_at = None;
                self.edge_detector.mark_returned();
            }
            ControlMessage::InputBlocked { blocked } => self.peer_blocked = blocked,
            ControlMessage::StayAwake => self.switcher.stay_awake(!self.input_blocked),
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
                self.topology.move_link(link);
            }
            ControlMessage::FileRead {
                req_id,
                transfer_id,
                index,
                offset,
                len,
            } => match &self.file_server {
                Some(server) if self.clipboard_engine.sends(MIME_FILES) => {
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
            | ControlMessage::WakeAdapters { .. }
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
            | ControlMessage::WindowStreamDeclined { .. }
            | ControlMessage::VideoCodecs { .. }) => {
                if let Some(tx) = &self.stream_ev_tx {
                    let _ = tx.try_send(msg);
                }
            }
            ControlMessage::WindowStreamInput { stream_id, event } => {
                // The peer's mouse is here, so its app window only tells where it was before. Going
                // there would take the cursor off the screen in the middle of a movement.
                let left_the_window = self.remote_controlling_us && event.uses_mouse();
                if !left_the_window
                    && let Some(target) = self.outbound_streams.get(&stream_id).cloned()
                {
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
            | ControlMessage::GamepadError { .. }
            | ControlMessage::DriverStatus { .. }) => {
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
        let asked = matches!(
            event,
            StreamInputEvent::FocusRequest | StreamInputEvent::MouseButton { pressed: true, .. }
        );
        let needs_focus = asked
            || matches!(
                event,
                StreamInputEvent::MouseWheel { .. }
                    | StreamInputEvent::KeyEvent { pressed: true, .. }
            );
        if needs_focus && let StreamTarget::Window(win_id) = target {
            self.focus_before_next(*win_id, asked);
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
                    let before = self.resized.get(id).copied();
                    if let Some(resized) =
                        kvm_stream::resize_sent_window(id.0, size, &self.virtual_rects, before)
                    {
                        self.resized.insert(*id, resized);
                    }
                }
            }
            StreamInputEvent::Scale { percent } => self.app_scale = Some(percent),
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

    /// Brings a streamed app to the front before the input that comes next. An app that hangs
    /// takes a while, and may not count as in front afterwards. Only a click or the user asking for
    /// it tries again right away then, not every key.
    fn focus_before_next(&mut self, window: WindowId, asked: bool) {
        const AGAIN_AFTER: Duration = Duration::from_secs(1);
        let windows = self.switcher.window_manager();
        let last = Arc::clone(&self.last_stream_focus);
        self.emulation.before_next(Box::new(move || {
            if windows.is_foreground_window(window) {
                return;
            }
            let mut last = last.lock().expect("stream focus poisoned");
            let just_tried = last.is_some_and(|(w, at)| w == window && at.elapsed() < AGAIN_AFTER);
            if asked || !just_tried {
                let _ = windows.focus_window(window);
                *last = Some((window, Instant::now()));
            }
        }));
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
        // It would stay where it waited, at the other side of the screen.
        if self.forwarding_active && !self.away_with_another() {
            self.restore_cursor();
        }
    }
}

/// For the log, when handling it takes long.
const fn name_of(msg: &ControlMessage) -> &'static str {
    match msg {
        ControlMessage::KeyEvent { .. } => "a key from the other PC",
        ControlMessage::MouseButton { .. } => "a click from the other PC",
        ControlMessage::MouseWheel { .. } => "the wheel of the other PC",
        ControlMessage::ScreenEdgeEnter { .. } | ControlMessage::SwitchEnter => {
            "the mouse coming in"
        }
        ControlMessage::ScreenEdgeLeave | ControlMessage::ScreenEdgeReturn { .. } => {
            "the mouse going back"
        }
        ControlMessage::ClipboardOffer { .. } | ControlMessage::ClipboardChunk { .. } => {
            "the clipboard of the other PC"
        }
        ControlMessage::WindowListSnapshot { .. } => "the window list of the other PC",
        ControlMessage::WindowStreamInput { event, .. } => match event {
            StreamInputEvent::Resize { .. } => "the size of a streamed app",
            StreamInputEvent::KeyEvent { .. } => "a key for a streamed app",
            _ => "the mouse in a streamed app",
        },
        _ => "a message from the other PC",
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
