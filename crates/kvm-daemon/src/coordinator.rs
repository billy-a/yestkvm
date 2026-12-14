use kvm_core::{LockFreeDeltaCoalescer, ModifierKey, ModifierState, NetworkQuality};
use kvm_input_capture::logic::vk_to_modifier;
use kvm_input_capture::{CaptureConfig, CapturedInputEvent, InputCapture};
use kvm_input_emulation::{EmulatedInputEvent, InputEmulation};
use kvm_proto::{CoalescerPump, ControlMessage, HybridSession, SessionEvent, TransportSession};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::task::JoinHandle;

/// Coordinates bidirectional input capture, 8000Hz mouse coalescing, and OS emulation
/// over an authenticated [`HybridSession`].
pub struct SessionCoordinator {
    session: Arc<HybridSession>,
    coalescer: Arc<LockFreeDeltaCoalescer>,
    pump: Arc<CoalescerPump>,
    pump_stop: Arc<AtomicBool>,
    pump_handle: Option<JoinHandle<()>>,
    capture: Box<dyn InputCapture>,
    capture_rx: flume::Receiver<CapturedInputEvent>,
    emulation: Box<dyn InputEmulation>,
    outbound_modifiers: ModifierState,
    inbound_modifiers: ModifierState,
    forwarding_active: bool,
}

impl SessionCoordinator {
    pub fn start(
        session: Arc<HybridSession>,
        mut capture: Box<dyn InputCapture>,
        emulation: Box<dyn InputEmulation>,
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

        Ok(Self {
            session,
            coalescer,
            pump,
            pump_stop,
            pump_handle,
            capture,
            capture_rx,
            emulation,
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
                        Ok(Some(reason))
                    }
                    Err(_) => {
                        self.release_local_inbound_modifiers();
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
                self.set_forwarding_active(false);
            }
            CapturedInputEvent::OverlayTrigger
            | CapturedInputEvent::OverlayNavigate { .. }
            | CapturedInputEvent::OverlayQueryChar(_)
            | CapturedInputEvent::OverlayBackspace
            | CapturedInputEvent::OverlayCommit
            | CapturedInputEvent::OverlayCancel => {
                tracing::debug!(
                    ?event,
                    "overlay event queued (UI wiring completes in Phase 1B)"
                );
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
            other => {
                tracing::debug!(?other, "received control message reserved for Phase 1B/1C");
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
