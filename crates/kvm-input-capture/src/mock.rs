use crate::{CaptureConfig, CaptureError, CapturedInputEvent, InputCapture};
use kvm_core::LockFreeDeltaCoalescer;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Deterministic in-memory input capture double for CI loopback tests.
#[derive(Default)]
pub struct MockInputCapture {
    tx: Option<flume::Sender<CapturedInputEvent>>,
    coalescer: Option<Arc<LockFreeDeltaCoalescer>>,
    forwarding_active: Arc<AtomicBool>,
    overlay_active: Arc<AtomicBool>,
    running: bool,
}

impl MockInputCapture {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn emit_test_event(&self, event: CapturedInputEvent) -> Result<(), CaptureError> {
        if let (CapturedInputEvent::MouseDelta { dx, dy }, Some(coalescer)) =
            (event, self.coalescer.as_ref())
        {
            coalescer.push_delta(dx, dy);
            return Ok(());
        }
        let tx = self
            .tx
            .as_ref()
            .ok_or_else(|| CaptureError::Backend("mock capture not started".into()))?;
        tx.send(event)
            .map_err(|e| CaptureError::Backend(e.to_string()))
    }

    pub fn is_forwarding_active(&self) -> bool {
        self.forwarding_active.load(Ordering::Acquire)
    }

    pub fn is_overlay_active(&self) -> bool {
        self.overlay_active.load(Ordering::Acquire)
    }
}

impl InputCapture for MockInputCapture {
    fn start(
        &mut self,
        _config: CaptureConfig,
        coalescer: Arc<LockFreeDeltaCoalescer>,
    ) -> Result<flume::Receiver<CapturedInputEvent>, CaptureError> {
        if self.running {
            return Err(CaptureError::AlreadyRunning);
        }
        let (tx, rx) = flume::unbounded();
        self.tx = Some(tx);
        self.coalescer = Some(coalescer);
        self.running = true;
        Ok(rx)
    }

    fn set_forwarding_active(&mut self, active: bool) {
        self.forwarding_active.store(active, Ordering::Release);
    }

    fn set_overlay_active(&mut self, active: bool) {
        self.overlay_active.store(active, Ordering::Release);
    }

    fn stop(&mut self) -> Result<(), CaptureError> {
        self.tx = None;
        self.coalescer = None;
        self.running = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mock_capture_routes_mouse_deltas_to_coalescer() {
        let mut capture = MockInputCapture::new();
        let coalescer = Arc::new(LockFreeDeltaCoalescer::new());
        let rx = capture
            .start(CaptureConfig::default(), Arc::clone(&coalescer))
            .unwrap();

        capture
            .emit_test_event(CapturedInputEvent::MouseDelta { dx: 12, dy: -4 })
            .unwrap();
        capture
            .emit_test_event(CapturedInputEvent::OverlayTrigger)
            .unwrap();

        let drained = coalescer.drain();
        assert_eq!((drained.dx, drained.dy), (12, -4));
        assert_eq!(rx.recv().unwrap(), CapturedInputEvent::OverlayTrigger);
    }
}
