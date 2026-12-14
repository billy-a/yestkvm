use crate::clipboard::{ClipboardProvider, ClipboardSyncEngine, MockClipboardProvider};
use crate::window_sync::UnifiedSwitcherEngine;
use kvm_core::{
    DpiDeltaScaler, DpiScale, EdgeDetector, EdgeTransition, LockFreeDeltaCoalescer, ModifierKey,
    ModifierState, MonitorLink, MonitorRect, MonitorTopology, NetworkQuality, PeerId, ScreenEdge,
    WindowId,
};
use kvm_input_capture::logic::vk_to_modifier;
use kvm_input_capture::{CaptureConfig, CapturedInputEvent, InputCapture};
use kvm_input_emulation::{EmulatedInputEvent, InputEmulation};
use kvm_ipc::OverlayIpcEvent;
use kvm_proto::{
    CoalescerPump, ControlMessage, FocusOutcome, HybridSession, SessionEvent, TransportSession,
};
use kvm_window_mgr::WindowManager;
use kvm_window_mgr::mock::MockWindowManager;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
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
    forwarding_active: bool,
    unified_alt_tab: bool,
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
            forwarding_active: initial_forwarding,
            unified_alt_tab: true,
        })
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
            self.release_remote_modifiers();
        }
        self.forwarding_active = active;
        self.capture.set_forwarding_active(active);
    }

    pub fn is_forwarding_active(&self) -> bool {
        self.forwarding_active
    }

    /// Toggles whether `Alt+Tab` opens yestkvm's cross-PC switcher (`true`) or passes
    /// directly through to Windows's native OS Alt+Tab switcher (`false`).
    pub fn set_unified_alt_tab(&mut self, enabled: bool) {
        self.unified_alt_tab = enabled;
        self.capture.set_swallow_alt_tab(enabled);
        if !enabled {
            self.switcher.cancel_overlay();
            self.capture.set_overlay_active(false);
            self.emit_overlay_event(OverlayIpcEvent::Hide);
        }
    }

    pub fn is_unified_alt_tab(&self) -> bool {
        self.unified_alt_tab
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
        if self.forwarding_active {
            return None;
        }
        let local_peer = self.switcher.local_peer_id();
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
        Some((edge, transition))
    }

    /// Focuses either a local window or asks the connected remote peer to escalate focus.
    pub fn focus_window_via_ipc(
        &mut self,
        target_peer: PeerId,
        window_id: WindowId,
    ) -> FocusOutcome {
        if target_peer == self.switcher.local_peer_id() {
            let (outcome, _) = self.switcher.focus_local(window_id, false);
            self.set_forwarding_active(false);
            outcome
        } else {
            let _ = self.pump.flush_now();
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
                        let (dx, dy) = self.dpi_scaler.scale_delta(dgram.dx, dgram.dy);
                        if dx != 0 || dy != 0 {
                            self.emulation
                                .emit(EmulatedInputEvent::MouseMoveDelta { dx, dy })
                                .map_err(|e| format!("emulate delta: {e}"))?;
                        }
                        Ok(None)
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
                if self.forwarding_active {
                    self.coalescer.push_delta(dx, dy);
                }
            }
            CapturedInputEvent::MouseButton { button, pressed } => {
                if self.forwarding_active {
                    let _ = self.pump.flush_now();
                    let _ = self
                        .session
                        .send_control(ControlMessage::MouseButton { button, pressed });
                }
            }
            CapturedInputEvent::MouseWheel { delta_x, delta_y } => {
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
                self.switcher.cancel_overlay();
                self.capture.set_overlay_active(false);
                self.emit_overlay_event(OverlayIpcEvent::Hide);
                self.set_forwarding_active(false);
            }
            CapturedInputEvent::OverlayTrigger => {
                let _ = self.sync_local_windows();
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
                        let (outcome, _) = self.switcher.focus_local(target.window_id, false);
                        if outcome == FocusOutcome::ElevatedDenied {
                            tracing::warn!(
                                app = %target.app_name,
                                "UIPI blocked focus escalation to elevated local window; run yestkvm as Administrator for UIPI control"
                            );
                        }
                        self.set_forwarding_active(false);
                    } else {
                        let _ = self.pump.flush_now();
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
                if let Some(mod_key) = vk_to_modifier(virtual_key) {
                    self.inbound_modifiers.set_pressed(mod_key, pressed);
                }
                self.emulation
                    .emit(EmulatedInputEvent::Key {
                        scan_code,
                        virtual_key,
                        pressed,
                    })
                    .map_err(|e| format!("emulate key: {e}"))?;
            }
            ControlMessage::MouseButton { button, pressed } => {
                self.emulation
                    .emit(EmulatedInputEvent::MouseButton { button, pressed })
                    .map_err(|e| format!("emulate button: {e}"))?;
            }
            ControlMessage::MouseWheel { delta_x, delta_y } => {
                self.emulation
                    .emit(EmulatedInputEvent::MouseWheel { delta_x, delta_y })
                    .map_err(|e| format!("emulate wheel: {e}"))?;
            }
            ControlMessage::ScreenEdgeEnter { x, y } => {
                self.emulation
                    .emit(EmulatedInputEvent::MouseMoveAbs { x, y })
                    .map_err(|e| format!("warp cursor on screen edge enter: {e}"))?;
                self.forwarding_active = false;
                self.capture.set_forwarding_active(false);
            }
            ControlMessage::ScreenEdgeLeave => {
                self.release_local_inbound_modifiers();
            }
            ControlMessage::ScreenEdgeReturn { edge: _, x, y } => {
                self.set_forwarding_active(false);
                self.edge_detector.mark_returned();
                self.emulation
                    .emit(EmulatedInputEvent::MouseMoveAbs { x, y })
                    .map_err(|e| format!("warp cursor on screen edge return: {e}"))?;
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
                let (outcome, center) = self.switcher.focus_local(window_id, warp_cursor);
                if let (FocusOutcome::Focused, Some((cx, cy))) = (outcome, center) {
                    self.emulation
                        .emit(EmulatedInputEvent::MouseMoveAbs { x: cx, y: cy })
                        .map_err(|e| format!("warp cursor to focused window: {e}"))?;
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
            ControlMessage::WindowDelta { .. } | ControlMessage::Heartbeat { .. } => {}
        }
        Ok(())
    }

    fn release_remote_modifiers(&mut self) {
        let held = self.outbound_modifiers.drain_all_held();
        for key in held {
            let vk = modifier_to_vk(key);
            let _ = self.session.send_control(ControlMessage::KeyEvent {
                scan_code: 0,
                virtual_key: vk,
                pressed: false,
            });
        }
        let _ = self.session.send_control(ControlMessage::ScreenEdgeLeave);
    }

    fn release_local_inbound_modifiers(&mut self) {
        let held = self.inbound_modifiers.drain_all_held();
        if !held.is_empty()
            && let Err(e) = self.emulation.release_modifiers(&held)
        {
            tracing::error!("failed releasing held modifiers on disconnect: {e}");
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
