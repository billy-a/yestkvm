//! Windows input capture backend (`WH_KEYBOARD_LL` + mouse-only Raw Input).
//!
//! Phase 1A implementation invariants:
//! 1. Dedicated Win32 thread pumping blocking `GetMessageW` (never `PeekMessageW` spin loop).
//! 2. Zero blocking I/O, mutexes, or allocations inside `WH_KEYBOARD_LL` (`LowLevelHooksTimeout`).
//!    Swallow `Alt+Tab` by returning `LRESULT(1)` without calling `CallNextHookEx`.
//! 3. Register Raw Input ONLY for mouse devices (`HID_USAGE_GENERIC_MOUSE`), never keyboard,
//!    so `WH_KEYBOARD_LL` continues firing when same-process windows have focus.

use crate::{CaptureConfig, CaptureError, CapturedInputEvent, InputCapture};
use kvm_core::LockFreeDeltaCoalescer;
use std::sync::Arc;
use windows::Win32::Foundation::LRESULT;

/// Placeholder Windows capture backend implemented in Phase 1A.
#[derive(Default)]
pub struct WindowsInputCapture {
    forwarding_active: bool,
}

impl WindowsInputCapture {
    pub fn new() -> Self {
        Self::default()
    }

    /// Return value used by `WH_KEYBOARD_LL` when swallowing a keystroke such as `Alt+Tab`.
    pub const fn swallow_result() -> LRESULT {
        LRESULT(1)
    }
}

impl InputCapture for WindowsInputCapture {
    fn start(
        &mut self,
        _config: CaptureConfig,
        _coalescer: Arc<LockFreeDeltaCoalescer>,
    ) -> Result<flume::Receiver<CapturedInputEvent>, CaptureError> {
        Err(CaptureError::Backend(
            "Windows WH_KEYBOARD_LL capture hook lands in Phase 1A".into(),
        ))
    }

    fn set_forwarding_active(&mut self, active: bool) {
        self.forwarding_active = active;
    }

    fn stop(&mut self) -> Result<(), CaptureError> {
        Ok(())
    }
}
