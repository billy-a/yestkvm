use kvm_core::{LockFreeDeltaCoalescer, PeerId, UnifiedWindowAggregator, WindowId, WindowInfo};
use kvm_discovery::{InMemorySecretStore, SecretStore};
use kvm_input_capture::mock::MockInputCapture;
use kvm_input_capture::{CaptureConfig, CapturedInputEvent, InputCapture};
use kvm_input_emulation::mock::MockInputEmulation;
use kvm_input_emulation::{EmulatedInputEvent, InputEmulation};
use kvm_ipc::DEFAULT_IPC_ENDPOINT;
use kvm_proto::IconCache;
use kvm_window_mgr::mock::MockWindowManager;
use kvm_window_mgr::{FocusResult, WindowManager};
use std::sync::Arc;

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Exercises all Phase 0 trait contracts end-to-end with in-memory doubles.
fn verify_phase0_pipeline() -> Result<usize, String> {
    let peer = PeerId::from_bytes([7u8; 32]);
    let coalescer = Arc::new(LockFreeDeltaCoalescer::new());

    let mut capture = MockInputCapture::new();
    let rx = capture
        .start(CaptureConfig::default(), Arc::clone(&coalescer))
        .map_err(|e| e.to_string())?;
    capture
        .emit_test_event(CapturedInputEvent::MouseDelta { dx: 5, dy: -3 })
        .map_err(|e| e.to_string())?;
    capture
        .emit_test_event(CapturedInputEvent::OverlayTrigger)
        .map_err(|e| e.to_string())?;
    let _ = rx.try_recv();

    let delta = coalescer.drain();
    let mut emu = MockInputEmulation::new();
    emu.emit(EmulatedInputEvent::MouseMoveDelta {
        dx: delta.dx,
        dy: delta.dy,
    })
    .map_err(|e| e.to_string())?;

    let mut store = InMemorySecretStore::new();
    store
        .store_secret("phase0-self-test", b"ok")
        .map_err(|e| e.to_string())?;

    let win_mgr = MockWindowManager::new(vec![WindowInfo {
        peer_id: peer,
        peer_name: "Local".into(),
        window_id: WindowId(1),
        app_name: "yestkvm".into(),
        title: "Self-Test".into(),
        icon_hash: Some(IconCache::compute_hash(b"icon")),
        is_elevated: false,
        last_active_ms: 1,
    }]);

    let windows = win_mgr.list_windows().map_err(|e| e.to_string())?;
    let focus = win_mgr
        .focus_window(WindowId(1))
        .map_err(|e| e.to_string())?;
    if focus != FocusResult::Focused {
        return Err(format!("unexpected focus result: {focus:?}"));
    }

    let mut aggregator = UnifiedWindowAggregator::new();
    aggregator.replace_peer_windows(peer, windows);
    capture.stop().map_err(|e| e.to_string())?;
    Ok(aggregator.len())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("yestkvm-daemon {VERSION}");
        return;
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let window_count = verify_phase0_pipeline().expect("Phase 0 pipeline check succeeds");
    tracing::info!(
        version = VERSION,
        ipc_endpoint = DEFAULT_IPC_ENDPOINT,
        tracked_windows = window_count,
        "yestkvm-daemon Phase 0 scaffold verified; runtime loop arrives in Phase 1A"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase0_pipeline_smoke_test_passes() {
        assert_eq!(verify_phase0_pipeline().unwrap(), 1);
    }
}
