pub mod coalescer;
pub mod modifiers;
pub mod mru;
pub mod options;
pub mod topology;
pub mod types;

pub use coalescer::{CoalescedDelta, LockFreeDeltaCoalescer, NetworkQuality};
pub use modifiers::{ModifierKey, ModifierState, MouseButtonState};
pub use mru::{OverlaySessionState, UnifiedWindowAggregator};
pub use options::{ClipboardDirection, Hotkey, Options};
pub use topology::{
    DpiDeltaScaler, EdgeDetector, EdgeTransition, MonitorLink, MonitorTopology,
    map_edge_coordinates,
};
pub use types::{
    ARROW_CURSOR, DisplayOutputInfo, DpiScale, KvmState, MAX_CURSOR_SIZE, MonitorRect, PeerId,
    SYSTEM_CURSORS, ScreenEdge, StreamCursor, StreamInputEvent, StreamSpawnMode, StreamTarget,
    VddState, WindowId, WindowInfo,
};

/// Drivers of a PC that show devices of other PCs to its programs. True when usable right now.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DeviceDrivers {
    pub microphone: bool,
    pub gamepad: bool,
}

/// A network adapter that can start its PC when another one asks.
#[derive(Copy, Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct WakeAdapter {
    pub address: [u8; 6],
    /// It has a network, and Windows allows it to wake the PC.
    pub ready: bool,
}

/// Why the mouse and keyboard can't go to a connected PC right now.
#[derive(Copy, Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum PeerProblem {
    /// It shows its lock screen or an administrator prompt.
    Blocked,
    /// Nothing has come from it for a while.
    Silent,
}

/// State of one gamepad, with the ranges and button bits of XInput.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PadState {
    pub buttons: u16,
    pub left_trigger: u8,
    pub right_trigger: u8,
    /// Right and up are positive.
    pub left_stick: (i16, i16),
    pub right_stick: (i16, i16),
}

/// Name that another PC gives itself, made fit for one line on the screen.
pub fn tidy_name(name: &str) -> String {
    let name = name.chars().filter(|c| !c.is_control()).take(64);
    name.collect::<String>().trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_of_other_pcs_fit_one_line() {
        assert_eq!(tidy_name(" DESKTOP-A "), "DESKTOP-A");
        assert_eq!(tidy_name("a\r\nb\0"), "ab");
        assert_eq!(tidy_name(&"\u{e9}".repeat(500)).chars().count(), 64);
    }

    fn peer(byte: u8) -> PeerId {
        PeerId::from_bytes([byte; 32])
    }

    #[test]
    fn coalescer_sums_8000hz_deltas_without_loss() {
        let coalescer = LockFreeDeltaCoalescer::new();
        for i in 0..32 {
            let step = if i % 2 == 0 { 3 } else { -1 };
            coalescer.push_delta(step, 2);
        }

        let drained = coalescer.drain();
        assert_eq!(drained.dx, 32);
        assert_eq!(drained.dy, 64);
        assert_eq!(drained.report_count, 32);
        assert!(coalescer.drain().is_empty());
    }

    #[test]
    fn coalescer_network_reduction_matches_blueprint_math() {
        let ratio = NetworkQuality::WifiGood.packet_reduction_ratio(8000);
        assert!((ratio - 0.9375).abs() < 1e-9);
        assert_eq!(NetworkQuality::Ethernet.target_rate_hz(), 1000);
        assert_eq!(NetworkQuality::WifiJitter.target_rate_hz(), 250);
    }

    #[test]
    fn modifier_state_drains_all_held_keys() {
        let mut mods = ModifierState::new();
        mods.set_pressed(ModifierKey::LeftAlt, true);
        mods.set_pressed(ModifierKey::LeftShift, true);
        assert!(mods.is_alt_held());

        let released = mods.drain_all_held();
        assert_eq!(released, vec![ModifierKey::LeftAlt, ModifierKey::LeftShift]);
        assert!(!mods.any_pressed());
    }

    #[test]
    fn mouse_button_state_tracks_and_drains_held_buttons() {
        let mut btns = MouseButtonState::new();
        assert!(!btns.any_pressed());
        btns.set_pressed(1, true);
        btns.set_pressed(4, true);
        btns.set_pressed(9, true); // out of range ignored safely
        assert!(btns.is_pressed(1));
        assert!(btns.is_pressed(4));
        assert!(!btns.is_pressed(2));
        assert!(!btns.is_pressed(9));
        assert!(btns.any_pressed());

        btns.set_pressed(1, false);
        assert!(!btns.is_pressed(1));
        assert_eq!(btns.drain_all_held(), vec![4]);
        assert!(!btns.any_pressed());
        assert!(btns.drain_all_held().is_empty());
    }

    #[test]
    fn topology_maps_mixed_dpi_monitors_proportionally() {
        let p1 = peer(1);
        let p2 = peer(2);
        let mut topo = MonitorTopology::new();
        topo.set_peer_monitors(
            p1,
            vec![MonitorRect {
                id: "primary".into(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                dpi_scale: DpiScale(100),
            }],
        );
        topo.set_peer_monitors(
            p2,
            vec![MonitorRect {
                id: "4k-laptop".into(),
                x: 0,
                y: 0,
                width: 3840,
                height: 2160,
                dpi_scale: DpiScale(200),
            }],
        );
        topo.add_link(MonitorLink {
            source_peer: p1,
            source_monitor_id: "primary".into(),
            source_edge: ScreenEdge::Right,
            target_peer: p2,
            target_monitor_id: "4k-laptop".into(),
        });

        let crossed = topo
            .resolve_edge_crossing(p1, "primary", ScreenEdge::Right, 1919, 540)
            .expect("link exists");
        assert_eq!(crossed.target_peer, p2);
        assert_eq!(crossed.x, 1);
        assert!((crossed.y - 1080).abs() <= 1);
    }

    #[test]
    fn aggregator_orders_mru_and_filters_across_peers() {
        let p1 = peer(1);
        let p2 = peer(2);
        let mut agg = UnifiedWindowAggregator::new();
        agg.replace_peer_windows(
            p1,
            vec![WindowInfo {
                peer_id: p1,
                peer_name: "Workstation".into(),
                window_id: WindowId(10),
                app_name: "VS Code".into(),
                title: "coalescer.rs".into(),
                icon_hash: None,
                thumbnail_hash: None,
                is_elevated: false,
                last_active_ms: 100,
            }],
        );
        agg.replace_peer_windows(
            p2,
            vec![WindowInfo {
                peer_id: p2,
                peer_name: "Laptop".into(),
                window_id: WindowId(20),
                app_name: "Chrome".into(),
                title: "Pull Request #42".into(),
                icon_hash: None,
                thumbnail_hash: None,
                is_elevated: false,
                last_active_ms: 250,
            }],
        );

        let all = agg.query("");
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].window_id, WindowId(20));

        let filtered = agg.query("coal");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].app_name, "VS Code");

        let fuzzy_pr = agg.query("pr42");
        assert_eq!(fuzzy_pr.len(), 1);
        assert_eq!(fuzzy_pr[0].window_id, WindowId(20));

        let fuzzy_multi = agg.query("vsc coal");
        assert_eq!(fuzzy_multi.len(), 1);
        assert_eq!(fuzzy_multi[0].window_id, WindowId(10));
    }

    #[test]
    fn overlay_session_state_lifecycle_and_navigation() {
        let p1 = peer(1);
        let p2 = peer(2);
        let mut agg = UnifiedWindowAggregator::new();
        agg.replace_peer_windows(
            p1,
            vec![WindowInfo {
                peer_id: p1,
                peer_name: "PC-1".into(),
                window_id: WindowId(1),
                app_name: "Terminal".into(),
                title: "cargo test".into(),
                icon_hash: None,
                thumbnail_hash: None,
                is_elevated: false,
                last_active_ms: 500,
            }],
        );
        agg.replace_peer_windows(
            p2,
            vec![WindowInfo {
                peer_id: p2,
                peer_name: "PC-2".into(),
                window_id: WindowId(2),
                app_name: "Chrome".into(),
                title: "Pull Request #42".into(),
                icon_hash: None,
                thumbnail_hash: None,
                is_elevated: false,
                last_active_ms: 200,
            }],
        );

        let mut overlay = OverlaySessionState::new();
        overlay.open(&agg);
        assert!(overlay.active);
        // Defaults to index 1 (previous MRU window) when >= 2 windows exist.
        assert_eq!(overlay.selected().unwrap().window_id, WindowId(2));

        overlay.navigate(false);
        assert_eq!(overlay.selected().unwrap().window_id, WindowId(1));

        overlay.navigate(true);
        assert_eq!(overlay.selected().unwrap().window_id, WindowId(2));

        overlay.push_char('t', &agg);
        overlay.push_char('e', &agg);
        overlay.push_char('r', &agg);
        overlay.push_char('m', &agg);
        assert_eq!(overlay.selected().unwrap().app_name, "Terminal");

        let committed = overlay.commit().unwrap();
        assert_eq!(committed.window_id, WindowId(1));
        assert!(!overlay.active);
        assert!(overlay.visible_windows.is_empty());
    }

    #[test]
    fn dpi_delta_scaler_preserves_subpixel_remainders_across_mixed_dpi() {
        let mut up = DpiDeltaScaler::new(DpiScale(100), DpiScale(200));
        assert_eq!(up.scale_delta(3, -2), (6, -4));

        let mut down = DpiDeltaScaler::new(DpiScale(200), DpiScale(100));
        assert_eq!(down.scale_delta(1, -1), (0, 0));
        assert_eq!(down.scale_delta(1, -1), (1, -1));

        let mut unscaled = DpiDeltaScaler::new(DpiScale(150), DpiScale(100));
        unscaled.set_enabled(false);
        assert_eq!(unscaled.scale_delta(7, -5), (7, -5));
        unscaled.set_sensitivity_pct(75);
        assert_eq!(unscaled.scale_delta(4, -8), (3, -6));
        unscaled.set_sensitivity_pct(125);
        assert_eq!(unscaled.scale_delta(4, 4), (5, 5));
        unscaled.set_sensitivity_pct(150);
        assert_eq!(unscaled.scale_delta(4, -6), (6, -9));
        unscaled.set_sensitivity_pct(500);
        assert_eq!(unscaled.sensitivity_pct(), 400);
    }

    #[test]
    fn overlay_update_metadata_in_place_preserves_order_and_selection() {
        let p1 = peer(1);
        let p2 = peer(2);
        let mut agg = UnifiedWindowAggregator::new();
        agg.replace_peer_windows(
            p1,
            vec![WindowInfo {
                peer_id: p1,
                peer_name: "PC-1".into(),
                window_id: WindowId(1),
                app_name: "Terminal".into(),
                title: "Initial".into(),
                icon_hash: None,
                thumbnail_hash: None,
                is_elevated: false,
                last_active_ms: 500,
            }],
        );
        agg.replace_peer_windows(
            p2,
            vec![WindowInfo {
                peer_id: p2,
                peer_name: "PC-2".into(),
                window_id: WindowId(2),
                app_name: "Chrome".into(),
                title: "Remote".into(),
                icon_hash: None,
                thumbnail_hash: None,
                is_elevated: false,
                last_active_ms: 200,
            }],
        );

        let mut overlay = OverlaySessionState::new();
        overlay.open(&agg);
        assert_eq!(overlay.selected_index, 1);
        assert_eq!(overlay.visible_windows[0].window_id, WindowId(1));

        // Flip MRU timestamps in background aggregator + attach thumbnail/title update.
        let thumb = [0xABu8; 32];
        agg.replace_peer_windows(
            p2,
            vec![WindowInfo {
                peer_id: p2,
                peer_name: "PC-2".into(),
                window_id: WindowId(2),
                app_name: "Chrome".into(),
                title: "Updated Title".into(),
                icon_hash: None,
                thumbnail_hash: Some(thumb),
                is_elevated: false,
                last_active_ms: 9999,
            }],
        );

        overlay.update_metadata_in_place(&agg);
        assert_eq!(overlay.selected_index, 1);
        assert_eq!(overlay.visible_windows[0].window_id, WindowId(1));
        assert_eq!(overlay.visible_windows[1].title, "Updated Title");
        assert_eq!(overlay.visible_windows[1].thumbnail_hash, Some(thumb));
    }

    #[test]
    fn edge_detector_crosses_in_corners_and_rearms() {
        let p1 = peer(1);
        let p2 = peer(2);
        let mut topo = MonitorTopology::new();
        topo.set_peer_monitors(
            p1,
            vec![MonitorRect {
                id: "m1".into(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                dpi_scale: DpiScale(100),
            }],
        );
        topo.set_peer_monitors(
            p2,
            vec![MonitorRect {
                id: "m2".into(),
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
                dpi_scale: DpiScale(150),
            }],
        );
        topo.add_link(MonitorLink {
            source_peer: p1,
            source_monitor_id: "m1".into(),
            source_edge: ScreenEdge::Right,
            target_peer: p2,
            target_monitor_id: "m2".into(),
        });

        let mut detector = EdgeDetector::default();
        // The corners of the linked edge cross like the rest of it, also when the cursor came
        // along the top or bottom of the screen after returning. The other corners do not.
        for (y, target_y) in [(0, 0), (1079, 1438)] {
            assert!(detector.check_cursor(&topo, p1, 0, y).is_none());
            assert!(detector.is_armed());
            let (edge, transition) = detector
                .check_cursor(&topo, p1, 1919, y)
                .expect("corner crosses");
            assert_eq!((edge, transition.y), (ScreenEdge::Right, target_y));
            assert!(detector.check_cursor(&topo, p1, 1910, y).is_none());
            assert!(!detector.is_armed());
            assert!(detector.check_cursor(&topo, p1, 1500, y).is_none());
        }

        // Middle of linked right edge triggers transition and disarms detector.
        let (edge, transition) = detector
            .check_cursor(&topo, p1, 1919, 540)
            .expect("edge crossing expected");
        assert_eq!(edge, ScreenEdge::Right);
        assert_eq!(transition.target_peer, p2);
        assert!(!detector.is_armed());

        // Returning near the edge stays disarmed until cursor moves inward >= rearm_distance_px.
        assert!(detector.check_cursor(&topo, p1, 1919, 540).is_none());
        assert!(detector.check_cursor(&topo, p1, 1910, 540).is_none());
        assert!(detector.check_cursor(&topo, p1, 1880, 540).is_none());
        assert!(detector.is_armed());
        assert!(detector.check_cursor(&topo, p1, 1919, 540).is_some());
    }

    #[test]
    fn screen_edge_opposite_and_return_edge_directionality() {
        assert_eq!(ScreenEdge::Left.opposite(), ScreenEdge::Right);
        assert_eq!(ScreenEdge::Right.opposite(), ScreenEdge::Left);
        assert_eq!(ScreenEdge::Top.opposite(), ScreenEdge::Bottom);
        assert_eq!(ScreenEdge::Bottom.opposite(), ScreenEdge::Top);

        let p1 = peer(1);
        let p2 = peer(2);
        let mut topo = MonitorTopology::new();
        topo.set_peer_monitors(
            p1,
            vec![MonitorRect {
                id: "m1".into(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                dpi_scale: DpiScale(100),
            }],
        );
        topo.set_peer_monitors(
            p2,
            vec![MonitorRect {
                id: "m2".into(),
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
                dpi_scale: DpiScale(150),
            }],
        );
        topo.add_link(MonitorLink {
            source_peer: p2,
            source_monitor_id: "m2".into(),
            source_edge: ScreenEdge::Left,
            target_peer: p1,
            target_monitor_id: "m1".into(),
        });

        assert_eq!(topo.park_place(p1), Some((1919, 810)));
        assert_eq!(topo.primary_center(p1), Some((960, 540)));

        let detector = EdgeDetector::default();
        // Moving inward (+dx) at left edge must NOT trigger return.
        assert!(
            detector
                .check_return_edge(&topo, p2, p1, 0, 720, 5, 0)
                .is_none()
        );
        // Corners go back too, but only when pushed towards the linked edge.
        for y in [0, 1439] {
            assert!(
                detector
                    .check_return_edge(&topo, p2, p1, 0, y, -5, 0)
                    .is_some()
            );
            let along = if y == 0 { -5 } else { 5 };
            assert!(
                detector
                    .check_return_edge(&topo, p2, p1, 0, y, 0, along)
                    .is_none()
            );
        }
        // Pushing outward (-dx) along left edge returns to p1 6px inside right edge.
        let (edge, transition) = detector
            .check_return_edge(&topo, p2, p1, 1, 720, -4, 0)
            .expect("outward return edge triggers");
        assert_eq!(edge, ScreenEdge::Left);
        assert_eq!(transition.target_peer, p1);
        assert_eq!(transition.x, 1913);
        assert!((transition.y - 540).abs() <= 1);
    }
}
