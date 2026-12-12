use crate::types::{MonitorRect, PeerId, ScreenEdge};
use serde::{Deserialize, Serialize};

/// Directed screen-edge adjacency rule connecting two monitors across peers.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MonitorLink {
    pub source_peer: PeerId,
    pub source_monitor_id: String,
    pub source_edge: ScreenEdge,
    pub target_peer: PeerId,
    pub target_monitor_id: String,
}

/// Computed entry coordinates on a destination monitor after an edge transition.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EdgeTransition {
    pub target_peer: PeerId,
    pub target_monitor_id: String,
    pub x: i32,
    pub y: i32,
}

/// Multi-monitor topology across peers with DPI-proportional coordinate mapping.
#[derive(Clone, Debug, Default)]
pub struct MonitorTopology {
    monitors: Vec<(PeerId, MonitorRect)>,
    links: Vec<MonitorLink>,
}

impl MonitorTopology {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_peer_monitors(&mut self, peer_id: PeerId, peer_monitors: Vec<MonitorRect>) {
        self.monitors.retain(|(id, _)| *id != peer_id);
        for monitor in peer_monitors {
            self.monitors.push((peer_id, monitor));
        }
    }

    pub fn add_link(&mut self, link: MonitorLink) {
        self.links.retain(|existing| {
            !(existing.source_peer == link.source_peer
                && existing.source_monitor_id == link.source_monitor_id
                && existing.source_edge == link.source_edge)
        });
        self.links.push(link);
    }

    /// Resolves a screen-edge crossing into proportional target monitor coordinates.
    ///
    /// Mapping uses normalized `[0.0, 1.0]` span ratios rather than raw pixels so monitors
    /// with mismatched DPI scaling (e.g., 100% vs 200%) align smoothly without cursor jump.
    pub fn resolve_edge_crossing(
        &self,
        source_peer: PeerId,
        source_monitor_id: &str,
        edge: ScreenEdge,
        cursor_x: i32,
        cursor_y: i32,
    ) -> Option<EdgeTransition> {
        let link = self.links.iter().find(|l| {
            l.source_peer == source_peer
                && l.source_monitor_id == source_monitor_id
                && l.source_edge == edge
        })?;

        let source_mon = self
            .monitors
            .iter()
            .find(|(p, m)| *p == source_peer && m.id == source_monitor_id)
            .map(|(_, m)| m)?;
        let target_mon = self
            .monitors
            .iter()
            .find(|(p, m)| *p == link.target_peer && m.id == link.target_monitor_id)
            .map(|(_, m)| m)?;

        let (x, y) = map_edge_coordinates(source_mon, target_mon, edge, cursor_x, cursor_y);
        Some(EdgeTransition {
            target_peer: link.target_peer,
            target_monitor_id: link.target_monitor_id.clone(),
            x,
            y,
        })
    }
}

/// Maps cursor position `(cursor_x, cursor_y)` proportionally from `source` edge onto `target`.
pub fn map_edge_coordinates(
    source: &MonitorRect,
    target: &MonitorRect,
    exited_edge: ScreenEdge,
    cursor_x: i32,
    cursor_y: i32,
) -> (i32, i32) {
    let target_max_x = target.x + target.width.max(1) - 1;
    let target_max_y = target.y + target.height.max(1) - 1;

    match exited_edge {
        ScreenEdge::Right => {
            let y =
                map_axis_proportional(cursor_y, source.y, source.height, target.y, target.height);
            (target.x + 1.min(target.width.max(1) - 1), y)
        }
        ScreenEdge::Left => {
            let y =
                map_axis_proportional(cursor_y, source.y, source.height, target.y, target.height);
            ((target_max_x - 1).max(target.x), y)
        }
        ScreenEdge::Bottom => {
            let x = map_axis_proportional(cursor_x, source.x, source.width, target.x, target.width);
            (x, target.y + 1.min(target.height.max(1) - 1))
        }
        ScreenEdge::Top => {
            let x = map_axis_proportional(cursor_x, source.x, source.width, target.x, target.width);
            (x, (target_max_y - 1).max(target.y))
        }
    }
}

fn map_axis_proportional(
    pos: i32,
    src_origin: i32,
    src_len: i32,
    dst_origin: i32,
    dst_len: i32,
) -> i32 {
    let safe_src_len = src_len.max(1) as f64;
    let safe_dst_len = (dst_len.max(1) - 1) as f64;
    let ratio = ((pos - src_origin) as f64 / safe_src_len).clamp(0.0, 1.0);
    dst_origin + (ratio * safe_dst_len).round() as i32
}
