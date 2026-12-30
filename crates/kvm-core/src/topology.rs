use crate::types::{MonitorRect, PeerId, ScreenEdge};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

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

    /// Links the same two monitors at the edge of `link` only, in both directions. Returns the
    /// direction back.
    pub fn move_link(&mut self, link: MonitorLink) -> MonitorLink {
        let back = MonitorLink {
            source_peer: link.target_peer,
            source_monitor_id: link.target_monitor_id.clone(),
            source_edge: link.source_edge.opposite(),
            target_peer: link.source_peer,
            target_monitor_id: link.source_monitor_id.clone(),
        };
        let same_monitors = |a: &MonitorLink, b: &MonitorLink| {
            (a.source_peer, a.target_peer) == (b.source_peer, b.target_peer)
                && a.source_monitor_id == b.source_monitor_id
                && a.target_monitor_id == b.target_monitor_id
        };
        self.links
            .retain(|l| !same_monitors(l, &link) && !same_monitors(l, &back));
        self.add_link(link);
        self.add_link(back.clone());
        back
    }

    pub fn remove_peer(&mut self, peer_id: PeerId) {
        self.monitors.retain(|(id, _)| *id != peer_id);
        self.links
            .retain(|l| l.source_peer != peer_id && l.target_peer != peer_id);
    }

    pub fn remove_link(
        &mut self,
        source_peer: PeerId,
        source_monitor_id: &str,
        source_edge: ScreenEdge,
    ) -> bool {
        let before = self.links.len();
        self.links.retain(|existing| {
            !(existing.source_peer == source_peer
                && existing.source_monitor_id == source_monitor_id
                && existing.source_edge == source_edge)
        });
        self.links.len() != before
    }

    pub fn peer_monitors(&self, peer_id: PeerId) -> Vec<MonitorRect> {
        self.monitors
            .iter()
            .filter_map(|(id, mon)| (*id == peer_id).then_some(mon.clone()))
            .collect()
    }

    pub fn all_monitors(&self) -> &[(PeerId, MonitorRect)] {
        &self.monitors
    }

    pub fn links(&self) -> &[MonitorLink] {
        &self.links
    }

    /// Returns the primary monitor for `peer_id` (containing `(0, 0)` if present, else first).
    fn primary_monitor(&self, peer_id: PeerId) -> Option<&MonitorRect> {
        self.find_monitor_at(peer_id, 0, 0).or_else(|| {
            self.monitors
                .iter()
                .find_map(|(id, mon)| (*id == peer_id).then_some(mon))
        })
    }

    /// Where the cursor of `peer_id` waits while the mouse is on another PC. It is hidden there, and
    /// where that fails only a sliver of it shows at the right edge. The corners are taken: the taskbar shows "Show desktop" at the bottom
    /// and a maximized window its close button at the top.
    pub fn park_place(&self, peer_id: PeerId) -> Option<(i32, i32)> {
        let mon = self.primary_monitor(peer_id)?;
        Some((
            mon.x + mon.width.max(1) - 1,
            mon.y + mon.height.max(1) * 3 / 4,
        ))
    }

    /// Where a cursor at `from` stops when it goes on in steps of `step` until it reaches an edge
    /// of its monitor.
    pub fn stop_at_edge(
        &self,
        peer_id: PeerId,
        from: (i32, i32),
        step: (i32, i32),
    ) -> Option<(i32, i32)> {
        let mon = self.find_monitor_at(peer_id, from.0, from.1)?;
        let (max_x, max_y) = (mon.x + mon.width.max(1) - 1, mon.y + mon.height.max(1) - 1);
        let steps_to_edge = |at: i32, step: i32, min: i32, max: i32| match step.signum() {
            0 => f64::INFINITY,
            1 => f64::from(max - at) / f64::from(step),
            _ => f64::from(min - at) / f64::from(step),
        };
        let steps = steps_to_edge(from.0, step.0, mon.x, max_x)
            .min(steps_to_edge(from.1, step.1, mon.y, max_y))
            .max(1.0);
        let stop = |at: i32, step: i32, min: i32, max: i32| {
            ((f64::from(at) + f64::from(step) * steps).round() as i32).clamp(min, max)
        };
        steps.is_finite().then(|| {
            (
                stop(from.0, step.0, mon.x, max_x),
                stop(from.1, step.1, mon.y, max_y),
            )
        })
    }

    /// Center coordinate of `peer_id`'s primary monitor for restoring local cursor focus.
    pub fn primary_center(&self, peer_id: PeerId) -> Option<(i32, i32)> {
        let mon = self.primary_monitor(peer_id)?;
        Some((mon.x + mon.width.max(1) / 2, mon.y + mon.height.max(1) / 2))
    }

    pub fn find_monitor_at(&self, peer_id: PeerId, x: i32, y: i32) -> Option<&MonitorRect> {
        self.monitors.iter().find_map(|(id, mon)| {
            if *id != peer_id {
                return None;
            }
            let max_x = mon.x + mon.width.max(1);
            let max_y = mon.y + mon.height.max(1);
            if x >= mon.x && x < max_x && y >= mon.y && y < max_y {
                Some(mon)
            } else {
                None
            }
        })
    }

    pub fn detect_edge_crossing_at(
        &self,
        source_peer: PeerId,
        cursor_x: i32,
        cursor_y: i32,
        threshold_px: i32,
    ) -> Option<(ScreenEdge, EdgeTransition)> {
        let mon = self.find_monitor_at(source_peer, cursor_x, cursor_y)?;
        touched_edges(mon, cursor_x, cursor_y, threshold_px.max(1)).find_map(|edge| {
            let transition =
                self.resolve_edge_crossing(source_peer, &mon.id, edge, cursor_x, cursor_y)?;
            Some((edge, transition))
        })
    }

    /// Whether the cursor is within `reach_px` of an edge that leads to another PC.
    fn near_linked_edge(&self, peer_id: PeerId, x: i32, y: i32, reach_px: i32) -> bool {
        self.find_monitor_at(peer_id, x, y).is_some_and(|mon| {
            touched_edges(mon, x, y, reach_px).any(|edge| {
                self.links.iter().any(|l| {
                    l.source_peer == peer_id
                        && l.source_monitor_id == mon.id
                        && l.source_edge == edge
                })
            })
        })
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
        self.resolve_edge_crossing_inset(
            source_peer,
            source_monitor_id,
            edge,
            cursor_x,
            cursor_y,
            1,
        )
    }

    /// Resolves a screen-edge crossing with a configurable inward `inset_px` on the target monitor.
    pub fn resolve_edge_crossing_inset(
        &self,
        source_peer: PeerId,
        source_monitor_id: &str,
        edge: ScreenEdge,
        cursor_x: i32,
        cursor_y: i32,
        inset_px: i32,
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

        let (x, y) =
            map_edge_coordinates_inset(source_mon, target_mon, edge, cursor_x, cursor_y, inset_px);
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
    map_edge_coordinates_inset(source, target, exited_edge, cursor_x, cursor_y, 1)
}

/// Maps cursor position `(cursor_x, cursor_y)` proportionally from `source` edge onto `target`,
/// placing the warped cursor `inset_px` inside the target edge to prevent immediate bounce-back.
pub fn map_edge_coordinates_inset(
    source: &MonitorRect,
    target: &MonitorRect,
    exited_edge: ScreenEdge,
    cursor_x: i32,
    cursor_y: i32,
    inset_px: i32,
) -> (i32, i32) {
    let target_max_x = target.x + target.width.max(1) - 1;
    let target_max_y = target.y + target.height.max(1) - 1;
    let inset_x = inset_px.max(0).min(target.width.max(1) - 1);
    let inset_y = inset_px.max(0).min(target.height.max(1) - 1);

    match exited_edge {
        ScreenEdge::Right => {
            let y =
                map_axis_proportional(cursor_y, source.y, source.height, target.y, target.height);
            (target.x + inset_x, y)
        }
        ScreenEdge::Left => {
            let y =
                map_axis_proportional(cursor_y, source.y, source.height, target.y, target.height);
            ((target_max_x - inset_x).max(target.x), y)
        }
        ScreenEdge::Bottom => {
            let x = map_axis_proportional(cursor_x, source.x, source.width, target.x, target.width);
            (x, target.y + inset_y)
        }
        ScreenEdge::Top => {
            let x = map_axis_proportional(cursor_x, source.x, source.width, target.x, target.width);
            (x, (target_max_y - inset_y).max(target.y))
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

/// The edges of `mon` within `reach_px` of the cursor, which are two in a corner.
fn touched_edges(
    mon: &MonitorRect,
    x: i32,
    y: i32,
    reach_px: i32,
) -> impl Iterator<Item = ScreenEdge> + use<> {
    let max_x = mon.x + mon.width.max(1) - 1;
    let max_y = mon.y + mon.height.max(1) - 1;
    [
        (x < mon.x + reach_px, ScreenEdge::Left),
        (x > max_x - reach_px, ScreenEdge::Right),
        (y < mon.y + reach_px, ScreenEdge::Top),
        (y > max_y - reach_px, ScreenEdge::Bottom),
    ]
    .into_iter()
    .filter_map(|(touched, edge)| touched.then_some(edge))
}

/// Scales raw relative mouse deltas across mixed-DPI displays while preserving
/// sub-pixel fractional remainders so slow cursor movement never stalls.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct DpiDeltaScaler {
    source_dpi: crate::types::DpiScale,
    target_dpi: crate::types::DpiScale,
    enabled: bool,
    sensitivity_pct: u16,
    rem_x: f64,
    rem_y: f64,
}

impl Default for DpiDeltaScaler {
    fn default() -> Self {
        Self::new(
            crate::types::DpiScale::STANDARD,
            crate::types::DpiScale::STANDARD,
        )
    }
}

impl DpiDeltaScaler {
    pub fn new(source_dpi: crate::types::DpiScale, target_dpi: crate::types::DpiScale) -> Self {
        Self {
            source_dpi,
            target_dpi,
            enabled: true,
            sensitivity_pct: 100,
            rem_x: 0.0,
            rem_y: 0.0,
        }
    }

    pub fn set_scales(
        &mut self,
        source_dpi: crate::types::DpiScale,
        target_dpi: crate::types::DpiScale,
    ) {
        if self.source_dpi != source_dpi || self.target_dpi != target_dpi {
            self.source_dpi = source_dpi;
            self.target_dpi = target_dpi;
            self.reset_remainder();
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        if self.enabled != enabled {
            self.enabled = enabled;
            self.reset_remainder();
        }
    }

    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn set_sensitivity_pct(&mut self, pct: u16) {
        let clamped = pct.clamp(25, 400);
        if self.sensitivity_pct != clamped {
            self.sensitivity_pct = clamped;
            self.reset_remainder();
        }
    }

    pub const fn sensitivity_pct(&self) -> u16 {
        self.sensitivity_pct
    }

    pub fn reset_remainder(&mut self) {
        self.rem_x = 0.0;
        self.rem_y = 0.0;
    }

    pub fn ratio(&self) -> f64 {
        let dpi_ratio = if self.enabled {
            self.target_dpi.factor() / self.source_dpi.factor()
        } else {
            1.0
        };
        dpi_ratio * (f64::from(self.sensitivity_pct) / 100.0)
    }

    pub fn scale_delta(&mut self, dx: i32, dy: i32) -> (i32, i32) {
        let ratio = self.ratio();
        if (ratio - 1.0).abs() < 1e-6 {
            return (dx, dy);
        }
        let sx = f64::from(dx) * ratio + self.rem_x;
        let sy = f64::from(dy) * ratio + self.rem_y;
        let out_x = sx.trunc() as i32;
        let out_y = sy.trunc() as i32;
        self.rem_x = sx - f64::from(out_x);
        self.rem_y = sy - f64::from(out_y);
        (out_x, out_y)
    }
}

/// How long the linked edge stays shut for a cursor that has just come back and is still near it.
const REARM_AFTER: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Disarmed {
    since: Instant,
    /// The cursor was seen next to the edge and not on it, so touching it again is a push. One
    /// that waits on the edge must not cross by itself.
    off_the_edge: bool,
}

/// Stateful screen-edge crossing detector with return hysteresis.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EdgeDetector {
    threshold_px: i32,
    rearm_distance_px: i32,
    /// While it waits for the cursor to leave the linked edge.
    disarmed: Option<Disarmed>,
}

impl Default for EdgeDetector {
    fn default() -> Self {
        Self::new(1, 16)
    }
}

impl EdgeDetector {
    pub fn new(threshold_px: i32, rearm_distance_px: i32) -> Self {
        Self {
            threshold_px: threshold_px.max(1),
            rearm_distance_px: rearm_distance_px.max(1),
            disarmed: None,
        }
    }

    pub fn is_armed(&self) -> bool {
        self.disarmed.is_none()
    }

    /// Disarms edge triggering after returning from a remote peer, until the cursor moves inward.
    /// After [`REARM_AFTER`] a single pixel is enough.
    pub fn mark_returned(&mut self) {
        self.disarmed = Some(Disarmed {
            since: Instant::now(),
            off_the_edge: false,
        });
    }

    pub fn rearm(&mut self) {
        self.disarmed = None;
    }

    /// Evaluates cursor position against local monitor links; returns `Some` when armed
    /// and a linked edge is touched.
    pub fn check_cursor(
        &mut self,
        topology: &MonitorTopology,
        local_peer: PeerId,
        cursor_x: i32,
        cursor_y: i32,
    ) -> Option<(ScreenEdge, EdgeTransition)> {
        let hit =
            topology.detect_edge_crossing_at(local_peer, cursor_x, cursor_y, self.threshold_px);
        if let Some(disarmed) = &mut self.disarmed {
            // Edges without a PC behind them don't count, or a cursor that follows the top of
            // the screen would never cross again.
            let away = topology
                .find_monitor_at(local_peer, cursor_x, cursor_y)
                .is_some()
                && !topology.near_linked_edge(
                    local_peer,
                    cursor_x,
                    cursor_y,
                    self.rearm_distance_px,
                );
            disarmed.off_the_edge |= hit.is_none();
            if !away && !(disarmed.off_the_edge && disarmed.since.elapsed() >= REARM_AFTER) {
                return None;
            }
            self.disarmed = None;
        }

        let hit = hit?;
        self.mark_returned();
        Some(hit)
    }

    /// Evaluates whether a remotely controlled cursor on `local_peer` has pushed outward
    /// against a linked return edge back toward `target_peer`, preventing edge bounce.
    #[allow(clippy::too_many_arguments)]
    pub fn check_return_edge(
        &self,
        topology: &MonitorTopology,
        local_peer: PeerId,
        target_peer: PeerId,
        cursor_x: i32,
        cursor_y: i32,
        dx: i32,
        dy: i32,
    ) -> Option<(ScreenEdge, EdgeTransition)> {
        let mon = topology.find_monitor_at(local_peer, cursor_x, cursor_y)?;
        touched_edges(mon, cursor_x, cursor_y, 2)
            .filter(|edge| match edge {
                ScreenEdge::Left => dx < 0,
                ScreenEdge::Right => dx > 0,
                ScreenEdge::Top => dy < 0,
                ScreenEdge::Bottom => dy > 0,
            })
            .find_map(|edge| {
                let transition = topology.resolve_edge_crossing_inset(
                    local_peer, &mon.id, edge, cursor_x, cursor_y, 6,
                )?;
                (transition.target_peer == target_peer).then_some((edge, transition))
            })
    }
}
