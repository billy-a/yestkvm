use crate::{FocusResult, IconBitmap, WindowManager, WindowMgrError};
use kvm_core::{MonitorRect, WindowId, WindowInfo};
use std::collections::HashMap;
use std::sync::Mutex;

/// Deterministic in-memory window manager double for CI loopback tests.
#[derive(Default)]
pub struct MockWindowManager {
    windows: Mutex<Vec<WindowInfo>>,
    icons: Mutex<HashMap<WindowId, IconBitmap>>,
    centers: Mutex<HashMap<WindowId, (i32, i32)>>,
    monitors: Mutex<Vec<MonitorRect>>,
}

impl MockWindowManager {
    pub fn new(initial: Vec<WindowInfo>) -> Self {
        Self {
            windows: Mutex::new(initial),
            icons: Mutex::new(HashMap::new()),
            centers: Mutex::new(HashMap::new()),
            monitors: Mutex::new(Vec::new()),
        }
    }

    pub fn set_icon(&self, window_id: WindowId, icon: IconBitmap) {
        self.icons
            .lock()
            .expect("mock icon mutex poisoned")
            .insert(window_id, icon);
    }

    pub fn set_window_center(&self, window_id: WindowId, center: (i32, i32)) {
        self.centers
            .lock()
            .expect("mock center mutex poisoned")
            .insert(window_id, center);
    }

    pub fn set_windows(&self, next: Vec<WindowInfo>) {
        *self.windows.lock().expect("mock window mutex poisoned") = next;
    }

    pub fn set_monitors(&self, next: Vec<MonitorRect>) {
        *self.monitors.lock().expect("mock monitor mutex poisoned") = next;
    }
}

impl WindowManager for MockWindowManager {
    fn list_windows(&self) -> Result<Vec<WindowInfo>, WindowMgrError> {
        Ok(self
            .windows
            .lock()
            .expect("mock window mutex poisoned")
            .clone())
    }

    fn extract_icon(&self, window_id: WindowId) -> Result<Option<IconBitmap>, WindowMgrError> {
        Ok(self
            .icons
            .lock()
            .expect("mock icon mutex poisoned")
            .get(&window_id)
            .cloned())
    }

    fn focus_window(&self, window_id: WindowId) -> Result<FocusResult, WindowMgrError> {
        let guard = self.windows.lock().expect("mock window mutex poisoned");
        let Some(win) = guard.iter().find(|w| w.window_id == window_id) else {
            return Ok(FocusResult::NotFound);
        };
        if win.is_elevated {
            Ok(FocusResult::ElevatedDenied)
        } else {
            Ok(FocusResult::Focused)
        }
    }

    fn window_center(&self, window_id: WindowId) -> Result<Option<(i32, i32)>, WindowMgrError> {
        let centers = self.centers.lock().expect("mock center mutex poisoned");
        if let Some(pos) = centers.get(&window_id) {
            return Ok(Some(*pos));
        }
        let guard = self.windows.lock().expect("mock window mutex poisoned");
        if guard.iter().any(|w| w.window_id == window_id) {
            Ok(Some((640, 360)))
        } else {
            Ok(None)
        }
    }

    fn list_monitors(&self) -> Result<Vec<MonitorRect>, WindowMgrError> {
        Ok(self
            .monitors
            .lock()
            .expect("mock monitor mutex poisoned")
            .clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_core::PeerId;

    #[test]
    fn mock_window_manager_reports_uipi_for_elevated_windows() {
        let peer = PeerId::from_bytes([1u8; 32]);
        let mgr = MockWindowManager::new(vec![
            WindowInfo {
                peer_id: peer,
                peer_name: "PC-1".into(),
                window_id: WindowId(1),
                app_name: "Terminal".into(),
                title: "cargo test".into(),
                icon_hash: None,
                is_elevated: false,
                last_active_ms: 10,
            },
            WindowInfo {
                peer_id: peer,
                peer_name: "PC-1".into(),
                window_id: WindowId(2),
                app_name: "TaskMgr".into(),
                title: "Task Manager".into(),
                icon_hash: None,
                is_elevated: true,
                last_active_ms: 20,
            },
        ]);

        assert_eq!(mgr.focus_window(WindowId(1)).unwrap(), FocusResult::Focused);
        assert_eq!(
            mgr.focus_window(WindowId(2)).unwrap(),
            FocusResult::ElevatedDenied
        );
        assert_eq!(
            mgr.focus_window(WindowId(99)).unwrap(),
            FocusResult::NotFound
        );
        assert_eq!(mgr.window_center(WindowId(1)).unwrap(), Some((640, 360)));
        assert_eq!(mgr.window_center(WindowId(99)).unwrap(), None);
    }
}
