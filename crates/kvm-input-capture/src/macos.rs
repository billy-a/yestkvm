//! macOS input capture backend stub (`CGEventTap`, Phase 2).
//!
//! Uses `Option+Tab` as the safe default switcher shortcut with an optional `Cmd+Tab`
//! override, requiring Accessibility + Input Monitoring (`kTCCServiceListenEvent`).

use crate::{CaptureConfig, CaptureError, CapturedInputEvent, InputCapture};
use kvm_core::LockFreeDeltaCoalescer;
use std::sync::Arc;

#[derive(Default)]
pub struct MacosInputCapture;

impl InputCapture for MacosInputCapture {
    fn start(
        &mut self,
        _config: CaptureConfig,
        _coalescer: Arc<LockFreeDeltaCoalescer>,
    ) -> Result<flume::Receiver<CapturedInputEvent>, CaptureError> {
        Err(CaptureError::Backend(
            "macOS CGEventTap backend lands in Phase 2".into(),
        ))
    }

    fn set_forwarding_active(&mut self, _active: bool) {}

    fn stop(&mut self) -> Result<(), CaptureError> {
        Ok(())
    }
}
