use crate::types::{PeerId, WindowId, WindowInfo};
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use std::collections::{HashMap, HashSet};

/// Aggregates active windows across all paired peers in Most-Recently-Used (MRU) order.
#[derive(Clone, Debug, Default)]
pub struct UnifiedWindowAggregator {
    windows: HashMap<(PeerId, WindowId), WindowInfo>,
    /// Left out of [`Self::query`]: apps already listed through their window on the other PC.
    hidden: HashSet<(PeerId, WindowId)>,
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

    pub fn set_hidden(&mut self, hidden: HashSet<(PeerId, WindowId)>) {
        self.hidden = hidden;
    }

    fn listed(&self) -> impl Iterator<Item = &WindowInfo> {
        self.windows
            .iter()
            .filter(|(key, _)| !self.hidden.contains(key))
            .map(|(_, win)| win)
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

    /// Sets the icon of a tracked window that has none yet. Returns whether it did.
    pub fn set_icon_hash(&mut self, peer_id: PeerId, window_id: WindowId, hash: [u8; 32]) -> bool {
        self.windows
            .get_mut(&(peer_id, window_id))
            .filter(|w| w.icon_hash.is_none())
            .map(|w| w.icon_hash = Some(hash))
            .is_some()
    }

    /// Updates cached preview thumbnail hash on a tracked window if present.
    pub fn set_thumbnail_hash(&mut self, peer_id: PeerId, window_id: WindowId, hash: [u8; 32]) {
        if let Some(entry) = self.windows.get_mut(&(peer_id, window_id)) {
            entry.thumbnail_hash = Some(hash);
        }
    }

    /// Returns snapshots of all tracked windows owned by `peer_id`.
    pub fn peer_windows(&self, peer_id: PeerId) -> Vec<WindowInfo> {
        self.windows
            .iter()
            .filter_map(|((p, _), win)| (*p == peer_id).then_some(win.clone()))
            .collect()
    }

    /// Looks up a single tracked window by `(peer_id, window_id)`.
    pub fn get(&self, peer_id: PeerId, window_id: WindowId) -> Option<&WindowInfo> {
        self.windows.get(&(peer_id, window_id))
    }

    pub fn len(&self) -> usize {
        self.windows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.windows.is_empty()
    }

    /// Returns MRU-sorted windows matching an optional fuzzy query via `nucleo-matcher`.
    ///
    /// Empty queries return pure MRU order (`last_active_ms` descending). Non-empty queries
    /// rank by fuzzy match score descending, breaking ties by MRU timestamp.
    pub fn query(&self, filter: &str) -> Vec<&WindowInfo> {
        let needle = filter.trim();
        if needle.is_empty() {
            let mut all: Vec<&WindowInfo> = self.listed().collect();
            all.sort_by(|a, b| {
                b.last_active_ms
                    .cmp(&a.last_active_ms)
                    .then_with(|| a.peer_id.cmp(&b.peer_id))
                    .then_with(|| a.window_id.cmp(&b.window_id))
            });
            return all;
        }

        let pattern = Pattern::parse(needle, CaseMatching::Smart, Normalization::Smart);
        let mut matcher = Matcher::new(Config::DEFAULT);
        let mut utf32_buf = Vec::new();

        let mut scored: Vec<(u32, &WindowInfo)> = self
            .listed()
            .filter_map(|win| {
                let haystack = format!("{} {} {}", win.title, win.app_name, win.peer_name);
                utf32_buf.clear();
                let hay = Utf32Str::new(&haystack, &mut utf32_buf);
                pattern.score(hay, &mut matcher).map(|score| (score, win))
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

/// Deterministic state machine tracking the active Unified Alt+Tab overlay session.
#[derive(Clone, Debug, Default)]
pub struct OverlaySessionState {
    pub active: bool,
    pub query: String,
    pub selected_index: usize,
    pub visible_windows: Vec<WindowInfo>,
}

impl OverlaySessionState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Opens the overlay with `windows`, pre-selecting index `1` when >= 2 windows exist
    /// (matching standard `Alt+Tab` behavior to target the previous active window).
    pub fn open(&mut self, aggregator: &UnifiedWindowAggregator) {
        self.active = true;
        self.query.clear();
        self.visible_windows = aggregator.query("").into_iter().cloned().collect();
        self.selected_index = if self.visible_windows.len() >= 2 {
            1
        } else {
            0
        };
    }

    /// Moves selection forward or backward with wrap-around.
    pub fn navigate(&mut self, backward: bool) {
        let len = self.visible_windows.len();
        if len == 0 {
            self.selected_index = 0;
            return;
        }
        if backward {
            self.selected_index = if self.selected_index == 0 {
                len - 1
            } else {
                self.selected_index - 1
            };
        } else {
            self.selected_index = (self.selected_index + 1) % len;
        }
    }

    /// Appends a character to the live fuzzy filter and refreshes visible results.
    pub fn push_char(&mut self, ch: char, aggregator: &UnifiedWindowAggregator) {
        self.query.push(ch);
        self.refresh_query(aggregator);
    }

    /// Removes the last character from the fuzzy filter and refreshes visible results.
    pub fn backspace(&mut self, aggregator: &UnifiedWindowAggregator) {
        self.query.pop();
        self.refresh_query(aggregator);
    }

    /// Re-evaluates the current filter against updated MRU window snapshots.
    pub fn refresh_query(&mut self, aggregator: &UnifiedWindowAggregator) {
        self.visible_windows = aggregator.query(&self.query).into_iter().cloned().collect();
        self.selected_index = 0;
    }

    /// Refreshes icons, thumbnails, and titles in place while preserving card order and
    /// `selected_index` so an open Alt+Tab popup never jumps under the user's fingers.
    pub fn update_metadata_in_place(&mut self, aggregator: &UnifiedWindowAggregator) {
        for visible in &mut self.visible_windows {
            if let Some(latest) = aggregator.get(visible.peer_id, visible.window_id) {
                visible.icon_hash = latest.icon_hash;
                visible.thumbnail_hash = latest.thumbnail_hash;
                visible.title.clone_from(&latest.title);
            }
        }
    }

    /// Returns the currently highlighted window entry, if any.
    pub fn selected(&self) -> Option<&WindowInfo> {
        self.visible_windows.get(self.selected_index)
    }

    /// Commits selection, resets the overlay state, and returns the chosen window.
    pub fn commit(&mut self) -> Option<WindowInfo> {
        let chosen = self.selected().cloned();
        self.cancel();
        chosen
    }

    /// Dismisses the overlay without switching focus.
    pub fn cancel(&mut self) {
        self.active = false;
        self.query.clear();
        self.selected_index = 0;
        self.visible_windows.clear();
    }
}
