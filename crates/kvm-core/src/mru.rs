use crate::types::{PeerId, WindowId, WindowInfo};
use std::collections::HashMap;

/// Aggregates active windows across all paired peers in Most-Recently-Used (MRU) order.
#[derive(Clone, Debug, Default)]
pub struct UnifiedWindowAggregator {
    windows: HashMap<(PeerId, WindowId), WindowInfo>,
}

impl UnifiedWindowAggregator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the full active window snapshot for a given peer.
    pub fn replace_peer_windows(&mut self, peer_id: PeerId, entries: Vec<WindowInfo>) {
        self.windows.retain(|(p, _), _| *p != peer_id);
        for info in entries {
            self.windows.insert((peer_id, info.window_id), info);
        }
    }

    /// Removes all windows belonging to a disconnected or unpaired peer.
    pub fn remove_peer(&mut self, peer_id: PeerId) {
        self.windows.retain(|(p, _), _| *p != peer_id);
    }

    /// Updates activation timestamp when a window becomes focused locally or remotely.
    pub fn touch_active(&mut self, peer_id: PeerId, window_id: WindowId, timestamp_ms: u64) {
        if let Some(entry) = self.windows.get_mut(&(peer_id, window_id)) {
            entry.last_active_ms = timestamp_ms;
        }
    }

    pub fn len(&self) -> usize {
        self.windows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.windows.is_empty()
    }

    /// Returns MRU-sorted windows matching an optional case-insensitive filter string.
    ///
    /// Direct substring hits rank above subsequence matches, keeping MRU order within ties.
    pub fn query(&self, filter: &str) -> Vec<&WindowInfo> {
        let needle = filter.trim().to_ascii_lowercase();
        let mut scored: Vec<(u8, &WindowInfo)> = self
            .windows
            .values()
            .filter_map(|win| {
                if needle.is_empty() {
                    return Some((2, win));
                }
                let haystack = format!(
                    "{} {} {}",
                    win.title.to_ascii_lowercase(),
                    win.app_name.to_ascii_lowercase(),
                    win.peer_name.to_ascii_lowercase()
                );
                if haystack.contains(&needle) {
                    Some((2, win))
                } else if is_subsequence(&needle, &haystack) {
                    Some((1, win))
                } else {
                    None
                }
            })
            .collect();

        scored.sort_by(|(score_a, a), (score_b, b)| {
            score_b
                .cmp(score_a)
                .then_with(|| b.last_active_ms.cmp(&a.last_active_ms))
                .then_with(|| a.peer_id.cmp(&b.peer_id))
                .then_with(|| a.window_id.cmp(&b.window_id))
        });

        scored.into_iter().map(|(_, win)| win).collect()
    }
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut chars = needle.chars();
    let Some(mut target) = chars.next() else {
        return true;
    };
    for ch in haystack.chars() {
        if ch == target {
            match chars.next() {
                Some(next) => target = next,
                None => return true,
            }
        }
    }
    false
}
