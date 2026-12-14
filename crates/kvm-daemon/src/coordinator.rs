use crate::window_sync::UnifiedSwitcherEngine;
use kvm_core::{LockFreeDeltaCoalescer, ModifierKey, ModifierState, NetworkQuality};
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
/// cross-PC Unified Alt+Tab state, and SHA-256 icon synchronization over [`HybridSession`].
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
    overlay_tx: Option<flume::Sender<OverlayIpcEvent>>,
    outbound_modifiers: ModifierState,
    inbound_modifiers: ModifierState,
    forwarding_active: bool,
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
        mut capture: Box<dyn InputCapture>,
        emulation: Box<dyn InputEmulation>,
        window_mgr: Box<dyn WindowManager>,
        overlay_tx: Option<flume::Sender<OverlayIpcEvent>>,
        network_quality: NetworkQuality,
        initial_forwarding: bool,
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

        // Use a deterministic local peer ID distinct from remote peer ID until explicit wiring.
        let local_peer_id = kvm_core::PeerId::from_bytes([0u8; 32]);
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
            overlay_tx,
            outbound_modifiers: ModifierState::new(),
            inbound_modifiers: ModifierState::new(),
            forwarding_active: initial_forwarding,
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

    pub fn emulation_mut(&mut self) -> &mut dyn InputEmulation {
        self.emulation.as_mut()
    }

    /// Enumerates local active windows and transmits an updated `WindowListSnapshot` to the peer.
    pub fn sync_local_windows(&mut self) -> Result<(), String> {
        let snapshot = self.switcher.refresh_local_windows()?;
        let _ = self.session.send_control(snapshot);
        Ok(())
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
                        self.emulation
                            .emit(EmulatedInputEvent::MouseMoveDelta {
                                dx: dgram.dx,
                                dy: dgram.dy,
                            })
                            .map_err(|e| format!("emulate delta: {e}"))?;
                        Ok(None)
                    }
                    Ok(SessionEvent::Control(msg)) => {
                        self.handle_remote_control(msg)?;
                        Ok(None)
                    }
                    Ok(SessionEvent::Disconnected(reason)) => {
                        self.release_local_inbound_modifiers();
                        self.switcher.remove_peer(self.session.peer_id());
                        Ok(Some(reason))
                    }
                    Err(_) => {
                        self.release_local_inbound_modifiers();
                        self.switcher.remove_peer(self.session.peer_id());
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
            ControlMessage::ScreenEdgeLeave => {
                self.release_local_inbound_modifiers();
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
            other => {
                tracing::debug!(?other, "control message reserved for Phase 1C");
            }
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
