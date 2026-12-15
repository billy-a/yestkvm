use crate::clipboard::{ClipboardProvider, ClipboardSyncEngine, MockClipboardProvider};
use crate::window_sync::UnifiedSwitcherEngine;
use kvm_core::{
    DpiDeltaScaler, DpiScale, EdgeDetector, EdgeTransition, LockFreeDeltaCoalescer, ModifierKey,
    ModifierState, MonitorLink, MonitorRect, MonitorTopology, MouseButtonState, NetworkQuality,
    PeerId, ScreenEdge, StreamInputEvent, StreamTarget, WindowId,
};
use kvm_input_capture::logic::vk_to_modifier;
use kvm_input_capture::{CaptureConfig, CapturedInputEvent, InputCapture};
use kvm_input_emulation::{EmulatedInputEvent, InputEmulation};
use kvm_ipc::{DiagnosticsSnapshot, OverlayIpcEvent};
use kvm_proto::{
    CoalescerPump, ControlMessage, FocusOutcome, HybridSession, SessionEvent, TransportSession,
};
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
    emulation: Box<dyn InputEmulation>,
    switcher: UnifiedSwitcherEngine,
    clipboard_engine: ClipboardSyncEngine,
    clipboard_provider: Box<dyn ClipboardProvider>,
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
    entered_at: Option<Instant>,
    last_input_activity: Instant,
    return_grace: Duration,
    unified_alt_tab: bool,
    p2p_ev_tx: Option<flume::Sender<ControlMessage>>,
    stream_ev_tx: Option<flume::Sender<ControlMessage>>,
    drag_stream_tx: Option<flume::Sender<(WindowId, i32, i32)>>,
    drag_release_tx: Option<flume::Sender<()>>,
    exit_fullscreen_tx: Option<flume::Sender<()>>,
    window_streaming_enabled: bool,
    drag_to_stream_enabled: bool,
    extended_display_active: bool,
    drag_edge_since: Option<(WindowId, Instant)>,
    outbound_streams: HashMap<u64, StreamTarget>,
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
        let coalescer = Arc::new(LockFreeDeltaCoalescer::new());
        let capture_rx = capture
            .start(CaptureConfig::default(), Arc::clone(&coalescer))
            .map_err(|e| format!("start input capture: {e}"))?;
        capture.set_forwarding_active(initial_forwarding);

        let transport: Arc<dyn TransportSession> = session.clone();
        let pump = Arc::new(CoalescerPump::new(Arc::clone(&coalescer), transport));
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
            emulation,
            switcher,
            clipboard_engine: ClipboardSyncEngine::new(clipboard_enabled),
            clipboard_provider,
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
            entered_at: None,
            last_input_activity: Instant::now(),
            return_grace: Duration::from_millis(120),
            unified_alt_tab: true,
            p2p_ev_tx: None,
            stream_ev_tx: None,
            drag_stream_tx: None,
            drag_release_tx: None,
            exit_fullscreen_tx: None,
            window_streaming_enabled: false,
            drag_to_stream_enabled: true,
            extended_display_active: false,
            drag_edge_since: None,
            outbound_streams: HashMap::new(),
        })
    }

    pub fn set_p2p_event_sender(&mut self, tx: flume::Sender<ControlMessage>) {
        self.p2p_ev_tx = Some(tx);
    }

    pub fn set_stream_event_sender(&mut self, tx: flume::Sender<ControlMessage>) {
        self.stream_ev_tx = Some(tx);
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
            if !is_viewer {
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
    }

    pub fn unregister_outbound_stream(&mut self, stream_id: u64) {
        self.outbound_streams.remove(&stream_id);
    }

    pub fn clear_outbound_streams(&mut self) {
        self.outbound_streams.clear();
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
        }
        self.forwarding_active = active;
        self.capture.set_forwarding_active(active);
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
        if let Some((px, py)) = self
            .topology
            .primary_park_corner(self.switcher.local_peer_id())
        {
            let _ = self
                .emulation
                .emit(EmulatedInputEvent::MouseMoveAbs { x: px, y: py });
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
        let monitors = self.switcher.list_local_monitors()?;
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
        Ok(count)
    }

    /// Evaluates cursor position for screen-edge transition to the connected remote peer.
    pub fn process_local_cursor_pos(
        &mut self,
        cursor_x: i32,
        cursor_y: i32,
    ) -> Option<(ScreenEdge, EdgeTransition)> {
        if self.forwarding_active || self.extended_display_active || self.cursor_locked {
            self.drag_edge_since = None;
            return None;
        }
        let local_peer = self.switcher.local_peer_id();
        if self.window_streaming_enabled
            && self.drag_to_stream_enabled
            && let Some(drag_wid) = self.switcher.active_drag_window()
        {
            if let Some((edge, transition)) = self
                .topology
                .detect_edge_crossing_at(local_peer, cursor_x, cursor_y, 3)
                && transition.target_peer == self.session.peer_id()
            {
                let already_streaming = self
                    .outbound_streams
                    .values()
                    .any(|t| *t == StreamTarget::Window(drag_wid));
                if !already_streaming {
                    let now = Instant::now();
                    let triggered = match self.drag_edge_since {
                        Some((prev_wid, since)) if prev_wid == drag_wid => {
                            now.saturating_duration_since(since) >= Duration::from_millis(50)
                        }
                        _ => {
                            self.drag_edge_since = Some((drag_wid, now));
                            false
                        }
                    };
                    if triggered {
                        self.drag_edge_since = None;
                        self.switcher.cancel_drag_and_clamp(drag_wid);
                        if let Some(tx) = &self.drag_stream_tx {
                            let _ = tx.try_send((drag_wid, transition.x, transition.y));
                        }
                        self.edge_detector.mark_returned();
                        let _ = self.pump.flush_now();
                        let _ = self.session.send_control(ControlMessage::ScreenEdgeEnter {
                            x: transition.x,
                            y: transition.y,
                        });
                        self.remote_controlling_us = false;
                        self.entered_at = None;
                        self.set_forwarding_active(true);
                        self.park_local_cursor();
                        return Some((edge, transition));
                    }
                }
                return None;
            }
            self.drag_edge_since = None;
            return None;
        }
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
        self.remote_controlling_us = false;
        self.entered_at = None;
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
            let _ = self.pump.flush_now();
            self.edge_detector.mark_returned();
            self.park_local_cursor();
            let _ = self.session.send_control(ControlMessage::FocusWindowReq {
                window_id,
                warp_cursor: true,
            });
            self.set_forwarding_active(true);
            FocusOutcome::Focused
        }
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
                        if (dx != 0 || dy != 0)
                            && let Err(err) = self
                                .emulation
                                .emit(EmulatedInputEvent::MouseMoveDelta { dx, dy })
                        {
                            tracing::warn!(%err, "mouse delta skipped (UIPI or desktop state)");
                        }
                        if self.remote_controlling_us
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
                self.inbound_mouse_buttons.set_pressed(button, pressed);
                if button == 1
                    && !pressed
                    && let Some(tx) = &self.drag_release_tx
                {
                    let _ = tx.try_send(());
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
                self.forwarding_active = false;
                self.capture.set_forwarding_active(false);
                self.remote_controlling_us = true;
                self.entered_at = Some(Instant::now());
                self.edge_detector.mark_returned();
            }
            ControlMessage::ScreenEdgeLeave => {
                self.remote_controlling_us = false;
                self.entered_at = None;
                self.release_local_inbound_modifiers();
                self.park_local_cursor();
            }
            ControlMessage::ScreenEdgeReturn { edge: _, x, y } => {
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
                self.last_input_activity = Instant::now();
                self.forwarding_active = false;
                self.capture.set_forwarding_active(false);
                self.remote_controlling_us = true;
                self.entered_at = Some(Instant::now());
                self.edge_detector.mark_returned();
                self.maybe_exit_viewer_fullscreen_for_local_window(window_id);
                let (outcome, center) = self.switcher.focus_local(window_id, warp_cursor);
                if warp_cursor {
                    let target_pos = center
                        .or_else(|| self.topology.primary_center(self.switcher.local_peer_id()));
                    if let Some((cx, cy)) = target_pos
                        && let Err(err) = self
                            .emulation
                            .emit(EmulatedInputEvent::MouseMoveAbs { x: cx, y: cy })
                    {
                        tracing::warn!(%err, "warp cursor to focused window skipped (UIPI)");
                    }
                }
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
            | ControlMessage::DirectLinkTeardown) => {
                if let Some(tx) = &self.p2p_ev_tx {
                    let _ = tx.try_send(msg);
                }
            }
            msg @ (ControlMessage::WindowStreamOffer { .. }
            | ControlMessage::WindowStreamAnswer { .. }
            | ControlMessage::WindowStreamStop { .. }
            | ControlMessage::WindowStreamKeyframeReq { .. }) => {
                if let Some(tx) = &self.stream_ev_tx {
                    let _ = tx.try_send(msg);
                }
            }
            ControlMessage::WindowStreamInput { stream_id, event } => {
                if let Some(target) = self.outbound_streams.get(&stream_id).cloned() {
                    self.handle_window_stream_input(&target, event);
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
            StreamInputEvent::MouseButton { button, pressed } => {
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
