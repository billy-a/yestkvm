slint::include_modules!();

use kvm_core::WindowInfo;
use kvm_ipc::DEFAULT_IPC_ENDPOINT;
use slint::ModelRc;
use slint::VecModel;
use std::rc::Rc;

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn to_window_entry(info: &WindowInfo) -> WindowEntry {
    WindowEntry {
        app_name: info.app_name.as_str().into(),
        title: info.title.as_str().into(),
        peer_name: info.peer_name.as_str().into(),
        uipi_protected: info.is_elevated,
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("yestkvm-ui {VERSION}");
        return;
    }

    let overlay = UnifiedOverlay::new().expect("initialize Slint UnifiedOverlay window");
    let sample = WindowInfo {
        peer_id: kvm_core::PeerId::from_bytes([0u8; 32]),
        peer_name: "Local".into(),
        window_id: kvm_core::WindowId(1),
        app_name: "yestkvm".into(),
        title: format!("Phase 0 Overlay Shell ({DEFAULT_IPC_ENDPOINT})"),
        icon_hash: None,
        is_elevated: false,
        last_active_ms: 0,
    };
    let entries = Rc::new(VecModel::from(vec![to_window_entry(&sample)]));
    overlay.set_entries(ModelRc::from(entries));
    overlay.on_cancelled({
        let weak = overlay.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() {
                let _ = ui.hide();
            }
        }
    });
    overlay.run().expect("run Slint UnifiedOverlay event loop");
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_core::{PeerId, WindowId};

    #[test]
    fn maps_window_info_to_slint_entry() {
        let info = WindowInfo {
            peer_id: PeerId::from_bytes([2u8; 32]),
            peer_name: "Laptop".into(),
            window_id: WindowId(42),
            app_name: "Terminal".into(),
            title: "cargo test".into(),
            icon_hash: None,
            is_elevated: true,
            last_active_ms: 99,
        };
        let entry = to_window_entry(&info);
        assert_eq!(entry.app_name, "Terminal");
        assert_eq!(entry.peer_name, "Laptop");
        assert!(entry.uipi_protected);
        assert!(!DEFAULT_IPC_ENDPOINT.is_empty());
    }
}
