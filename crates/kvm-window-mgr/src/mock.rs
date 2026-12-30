use crate::{FocusResult, IconBitmap, WindowManager, WindowMgrError};
use kvm_core::{MonitorRect, StreamCursor, WindowId, WindowInfo};
use std::collections::HashMap;
use std::sync::Mutex;

/// Deterministic in-memory window manager double for CI loopback tests.
#[derive(Default)]
pub struct MockWindowManager {
    windows: Mutex<Vec<WindowInfo>>,
    icons: Mutex<HashMap<WindowId, IconBitmap>>,
    thumbnails: Mutex<HashMap<WindowId, IconBitmap>>,
    centers: Mutex<HashMap<WindowId, (i32, i32)>>,
    client_rects: Mutex<HashMap<WindowId, (i32, i32, i32, i32)>>,
    capture_rects: Mutex<HashMap<WindowId, (i32, i32, i32, i32)>>,
    foreground_window: Mutex<Option<WindowId>>,
    dragged_window: Mutex<Option<WindowId>>,
    own_dragged_window: Mutex<Option<WindowId>>,
    cursor_shape: Mutex<Option<StreamCursor>>,
    monitors: Mutex<Vec<MonitorRect>>,
    cursor: Mutex<Option<(i32, i32)>>,
    cursor_cover: Mutex<Option<(i32, i32)>>,
    mouse_button_held: Mutex<bool>,
    input_blocked: Mutex<bool>,
    kept_awake: Mutex<Vec<bool>>,
}

impl MockWindowManager {
    /// Where the cursor is hidden while it waits there.
    pub fn cursor_cover(&self) -> Option<(i32, i32)> {
        *self
            .cursor_cover
            .lock()
            .expect("mock cursor mutex poisoned")
    }

    pub fn new(initial: Vec<WindowInfo>) -> Self {
        Self {
            windows: Mutex::new(initial),
            icons: Mutex::new(HashMap::new()),
            thumbnails: Mutex::new(HashMap::new()),
            centers: Mutex::new(HashMap::new()),
            client_rects: Mutex::new(HashMap::new()),
            capture_rects: Mutex::new(HashMap::new()),
            foreground_window: Mutex::new(None),
            dragged_window: Mutex::new(None),
            own_dragged_window: Mutex::new(None),
            cursor_shape: Mutex::new(None),
            monitors: Mutex::new(Vec::new()),
            cursor: Mutex::new(None),
            cursor_cover: Mutex::new(None),
            mouse_button_held: Mutex::new(false),
            input_blocked: Mutex::new(false),
            kept_awake: Mutex::default(),
        }
    }

    pub fn set_input_blocked(&self, blocked: bool) {
        *self
            .input_blocked
            .lock()
            .expect("mock input mutex poisoned") = blocked;
    }

    /// Every [`WindowManager::stay_awake`] call, with whether it was for the screen too.
    pub fn kept_awake(&self) -> Vec<bool> {
        self.kept_awake
            .lock()
            .expect("mock awake mutex poisoned")
            .clone()
    }

    pub fn set_icon(&self, window_id: WindowId, icon: IconBitmap) {
        self.icons
            .lock()
            .expect("mock icon mutex poisoned")
            .insert(window_id, icon);
    }

    pub fn set_thumbnail(&self, window_id: WindowId, thumb: IconBitmap) {
        self.thumbnails
            .lock()
            .expect("mock thumbnail mutex poisoned")
            .insert(window_id, thumb);
    }

    pub fn set_cursor_pos(&self, pos: Option<(i32, i32)>) {
        *self.cursor.lock().expect("mock cursor mutex poisoned") = pos;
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

    pub fn set_dragged_window(&self, window_id: Option<WindowId>) {
        *self
            .dragged_window
            .lock()
            .expect("mock drag mutex poisoned") = window_id;
    }

    pub fn set_own_dragged_window(&self, window_id: Option<WindowId>) {
        *self
            .own_dragged_window
            .lock()
            .expect("mock drag mutex poisoned") = window_id;
    }

    pub fn set_cursor_shape(&self, shape: Option<StreamCursor>) {
        *self
            .cursor_shape
            .lock()
            .expect("mock cursor mutex poisoned") = shape;
    }

    pub fn set_window_client_rect(&self, window_id: WindowId, rect: (i32, i32, i32, i32)) {
        self.client_rects
            .lock()
            .expect("mock rect mutex poisoned")
            .insert(window_id, rect);
    }

    pub fn set_capture_rect(&self, window_id: WindowId, rect: (i32, i32, i32, i32)) {
        self.capture_rects
            .lock()
            .expect("mock capture rect mutex poisoned")
            .insert(window_id, rect);
    }

    pub fn set_foreground_window(&self, window_id: Option<WindowId>) {
        *self
            .foreground_window
            .lock()
            .expect("mock foreground mutex poisoned") = window_id;
    }

    pub fn set_mouse_button_held(&self, held: bool) {
        *self
            .mouse_button_held
            .lock()
            .expect("mock mouse button mutex poisoned") = held;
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
            *self
                .foreground_window
                .lock()
                .expect("mock foreground mutex poisoned") = Some(window_id);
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

    fn capture_thumbnail(
        &self,
        window_id: WindowId,
        _max_width: u32,
        _max_height: u32,
    ) -> Result<Option<IconBitmap>, WindowMgrError> {
        Ok(self
            .thumbnails
            .lock()
            .expect("mock thumbnail mutex poisoned")
            .get(&window_id)
            .cloned())
    }

    fn input_blocked(&self) -> bool {
        *self
            .input_blocked
            .lock()
            .expect("mock input mutex poisoned")
    }

    fn stay_awake(&self, screen_too: bool) {
        self.kept_awake
            .lock()
            .expect("mock awake mutex poisoned")
            .push(screen_too);
    }

    fn cursor_pos(&self) -> Option<(i32, i32)> {
        *self.cursor.lock().expect("mock cursor mutex poisoned")
    }

    fn cover_cursor(&self, place: Option<(i32, i32)>) {
        *self
            .cursor_cover
            .lock()
            .expect("mock cursor mutex poisoned") = place;
    }

    fn cursor_shape(&self) -> Option<StreamCursor> {
        self.cursor_shape
            .lock()
            .expect("mock cursor mutex poisoned")
            .clone()
    }

    fn any_mouse_button_held(&self) -> bool {
        *self
            .mouse_button_held
            .lock()
            .expect("mock mouse button mutex poisoned")
    }

    fn active_drag_window(&self) -> Option<WindowId> {
        *self
            .dragged_window
            .lock()
            .expect("mock drag mutex poisoned")
    }

    fn active_own_drag_window(&self) -> Option<WindowId> {
        *self
            .own_dragged_window
            .lock()
            .expect("mock drag mutex poisoned")
    }

    fn window_client_rect(&self, window_id: WindowId) -> Option<(i32, i32, i32, i32)> {
        self.client_rects
            .lock()
            .expect("mock rect mutex poisoned")
            .get(&window_id)
            .copied()
    }

    fn window_capture_rect(&self, window_id: WindowId) -> Option<(i32, i32, i32, i32)> {
        self.capture_rects
            .lock()
            .expect("mock capture rect mutex poisoned")
            .get(&window_id)
            .copied()
            .or_else(|| self.window_client_rect(window_id))
    }

    fn is_foreground_window(&self, window_id: WindowId) -> bool {
        *self
            .foreground_window
            .lock()
            .expect("mock foreground mutex poisoned")
            == Some(window_id)
    }

    fn cancel_drag_and_clamp(&self, window_id: WindowId) {
        let mut guard = self
            .dragged_window
            .lock()
            .expect("mock drag mutex poisoned");
        if *guard == Some(window_id) {
            *guard = None;
        }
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
                thumbnail_hash: None,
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
                thumbnail_hash: None,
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
