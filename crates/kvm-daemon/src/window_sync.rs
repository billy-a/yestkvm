use crate::held_up::step;
use kvm_core::{
    OverlaySessionState, PeerId, StreamCursor, UnifiedWindowAggregator, WindowId, WindowInfo,
};
use kvm_ipc::OverlayWindowItem;
use kvm_proto::{ControlMessage, FocusOutcome, IconCache};
use kvm_window_mgr::{FocusResult, IconBitmap, WindowManager};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

const ICON_CHUNK_SIZE: usize = 8 * 1024;
const MAX_ICON_BLOB_BYTES: usize = 512 * 1024;
const THUMB_MAGIC: &[u8; 4] = b"PNG\x01";

/// Icons of windows, in the form of [`encode_icon_blob`].
pub type FetchedIcons = Vec<(WindowId, Vec<u8>)>;

#[derive(Default)]
struct PendingIconTransfer {
    total_len: u32,
    chunks: HashMap<u32, Vec<u8>>,
    received_bytes: usize,
}

/// Manages local window enumeration, SHA-256 icon caching, cross-PC MRU aggregation,
/// and the active Unified Alt+Tab overlay selection state.
pub struct UnifiedSwitcherEngine {
    local_peer_id: PeerId,
    window_mgr: Arc<dyn WindowManager>,
    aggregator: UnifiedWindowAggregator,
    icon_cache: IconCache,
    thumbnail_cache: IconCache,
    known_window_icons: HashMap<WindowId, [u8; 32]>,
    /// Windows whose icons another thread is getting now.
    fetching_icons: HashSet<WindowId>,
    icons_tx: flume::Sender<FetchedIcons>,
    icons_rx: flume::Receiver<FetchedIcons>,
    known_window_thumbs: HashMap<WindowId, [u8; 32]>,
    mru_seq: u64,
    known_window_mru: HashMap<(PeerId, WindowId), u64>,
    last_peer_foreground: HashMap<PeerId, WindowId>,
    last_thumb_capture: HashMap<WindowId, Instant>,
    last_thumb_broadcast: HashMap<WindowId, Instant>,
    pending_icons: HashMap<[u8; 32], PendingIconTransfer>,
    requested_icons: HashSet<[u8; 32]>,
    thumbnails_enabled: bool,
    viewer_sources: HashMap<WindowId, (PeerId, WindowId)>,
    overlay: OverlaySessionState,
}

impl UnifiedSwitcherEngine {
    pub fn new(local_peer_id: PeerId, window_mgr: Box<dyn WindowManager>) -> Self {
        let (icons_tx, icons_rx) = flume::unbounded();
        Self {
            local_peer_id,
            window_mgr: Arc::from(window_mgr),
            aggregator: UnifiedWindowAggregator::new(),
            icon_cache: IconCache::new(256),
            thumbnail_cache: IconCache::new(32),
            known_window_icons: HashMap::new(),
            fetching_icons: HashSet::new(),
            icons_tx,
            icons_rx,
            known_window_thumbs: HashMap::new(),
            mru_seq: 1_000,
            known_window_mru: HashMap::new(),
            last_peer_foreground: HashMap::new(),
            last_thumb_capture: HashMap::new(),
            last_thumb_broadcast: HashMap::new(),
            pending_icons: HashMap::new(),
            requested_icons: HashSet::new(),
            thumbnails_enabled: true,
            viewer_sources: HashMap::new(),
            overlay: OverlaySessionState::new(),
        }
    }

    pub fn set_thumbnails_enabled(&mut self, enabled: bool) {
        self.thumbnails_enabled = enabled;
    }

    fn next_mru_seq(&mut self) -> u64 {
        self.mru_seq = self.mru_seq.saturating_add(1);
        self.mru_seq
    }

    /// Replaces raw OS timestamps with a clock-skew-immune monotonic MRU sequence that
    /// promotes a peer window only when its foreground window genuinely changes.
    fn normalize_peer_mru(&mut self, peer_id: PeerId, windows: &mut [WindowInfo]) {
        let live_ids: HashSet<WindowId> = windows.iter().map(|w| w.window_id).collect();
        self.known_window_mru
            .retain(|(p, wid), _| *p != peer_id || live_ids.contains(wid));

        if windows.is_empty() {
            self.last_peer_foreground.remove(&peer_id);
            return;
        }

        let mut ranked: Vec<(usize, u64)> = windows
            .iter()
            .enumerate()
            .map(|(i, w)| (i, w.last_active_ms))
            .collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        let top_idx = ranked[0].0;
        let top_id = windows[top_idx].window_id;
        let is_initial = !self.last_peer_foreground.contains_key(&peer_id);

        if is_initial {
            let local_bonus = u64::from(peer_id == self.local_peer_id);
            for (rank, (idx, _)) in ranked.into_iter().enumerate() {
                let wid = windows[idx].window_id;
                let seq = 500u64.saturating_sub((rank as u64).saturating_mul(2)) + local_bonus;
                self.known_window_mru.insert((peer_id, wid), seq.max(1));
            }
            self.last_peer_foreground.insert(peer_id, top_id);
        } else {
            if self.last_peer_foreground.get(&peer_id) != Some(&top_id) {
                let promoted = self.next_mru_seq();
                self.known_window_mru.insert((peer_id, top_id), promoted);
                self.last_peer_foreground.insert(peer_id, top_id);
            }
            for win in windows.iter() {
                self.known_window_mru
                    .entry((peer_id, win.window_id))
                    .or_insert(1);
            }
        }

        for win in windows.iter_mut() {
            if let Some(&seq) = self.known_window_mru.get(&(peer_id, win.window_id)) {
                win.last_active_ms = seq;
            }
        }
    }

    /// Promotes `(peer_id, window_id)` to the front of cross-PC MRU ordering.
    pub fn bump_window_mru(&mut self, peer_id: PeerId, window_id: WindowId) {
        let seq = self.next_mru_seq();
        self.known_window_mru.insert((peer_id, window_id), seq);
        self.last_peer_foreground.insert(peer_id, window_id);
        self.aggregator.touch_active(peer_id, window_id, seq);
    }

    /// Selects at most `max_count` local windows needing preview capture:
    /// missing previews first, then at most one stale preview older than `refresh_after`.
    pub fn select_windows_for_thumbnail_capture(
        &self,
        max_count: usize,
        refresh_after: Duration,
    ) -> Vec<WindowId> {
        if max_count == 0 {
            return Vec::new();
        }
        let now = Instant::now();
        let local = self.aggregator.peer_windows(self.local_peer_id);
        let mut selected = Vec::with_capacity(max_count);

        for win in &local {
            if !self.known_window_thumbs.contains_key(&win.window_id) {
                selected.push(win.window_id);
                if selected.len() >= max_count {
                    return selected;
                }
            }
        }

        let mut oldest_stale: Option<(WindowId, Instant)> = None;
        for win in &local {
            if selected.contains(&win.window_id) {
                continue;
            }
            let stale_at = self.last_thumb_capture.get(&win.window_id).copied();
            let is_stale =
                stale_at.is_none_or(|t| now.saturating_duration_since(t) >= refresh_after);
            if is_stale {
                let ts = stale_at.unwrap_or(now - refresh_after);
                if oldest_stale.is_none_or(|(_, best)| ts < best) {
                    oldest_stale = Some((win.window_id, ts));
                }
            }
        }
        if let Some((stale_id, _)) = oldest_stale {
            selected.push(stale_id);
        }
        selected
    }

    pub const fn local_peer_id(&self) -> PeerId {
        self.local_peer_id
    }

    pub fn cached_icon_count(&self) -> usize {
        self.icon_cache.len()
    }

    pub fn cached_thumbnail_count(&self) -> usize {
        self.thumbnail_cache.len()
    }

    pub fn input_blocked(&self) -> bool {
        self.window_mgr.input_blocked()
    }

    pub fn stay_awake(&self, screen_too: bool) {
        self.window_mgr.stay_awake(screen_too);
    }

    pub fn cursor_pos(&self) -> Option<(i32, i32)> {
        self.window_mgr.cursor_pos()
    }

    pub fn cover_cursor(&self, place: Option<(i32, i32)>) {
        self.window_mgr.cover_cursor(place);
    }

    pub fn cursor_shape(&self) -> Option<StreamCursor> {
        self.window_mgr.cursor_shape()
    }

    pub fn any_mouse_button_held(&self) -> bool {
        self.window_mgr.any_mouse_button_held()
    }

    pub fn local_window_ids(&self) -> Vec<WindowId> {
        self.aggregator
            .peer_windows(self.local_peer_id)
            .into_iter()
            .map(|w| w.window_id)
            .collect()
    }

    pub fn has_local_windows(&self) -> bool {
        !self.aggregator.peer_windows(self.local_peer_id).is_empty()
    }

    pub fn list_local_monitors(&self) -> Result<Vec<kvm_core::MonitorRect>, String> {
        self.window_mgr
            .list_monitors()
            .map_err(|e| format!("list monitors failed: {e}"))
    }

    pub fn aggregator(&self) -> &UnifiedWindowAggregator {
        &self.aggregator
    }

    pub fn overlay(&self) -> &OverlaySessionState {
        &self.overlay
    }

    pub fn overlay_items(&self) -> Vec<OverlayWindowItem> {
        let mut items: Vec<_> = self
            .overlay
            .visible_windows
            .iter()
            .map(OverlayWindowItem::from)
            .collect();
        kvm_ipc::mark_streamed(&mut items, self.local_peer_id, &self.streamed_windows());
        items
    }

    /// Local windows that only show an app of another PC, with the name of that PC.
    pub fn streamed_windows(&self) -> Vec<(WindowId, String)> {
        self.viewer_sources
            .iter()
            .map(|(viewer, (peer, source))| {
                let pc = self
                    .aggregator
                    .get(*peer, *source)
                    .map_or("the other PC", |w| w.peer_name.as_str());
                (*viewer, pc.to_string())
            })
            .collect()
    }

    /// Enumerates active local windows and updates MRU state. Icons not seen before come later, see
    /// [`Self::fetched_icons`].
    pub fn refresh_local_windows(&mut self) -> Result<ControlMessage, String> {
        let mut windows = self
            .window_mgr
            .list_windows()
            .map_err(|e| format!("list windows failed: {e}"))?;

        for win in &mut windows {
            win.peer_id = self.local_peer_id;
            // Show the streamed app's own name and icon instead of ours.
            if let Some(source) = self
                .viewer_sources
                .get(&win.window_id)
                .and_then(|(peer, id)| self.aggregator.get(*peer, *id))
            {
                win.title.clone_from(&source.title);
                win.app_name.clone_from(&source.app_name);
                win.icon_hash = source.icon_hash;
            }
            if let Some(thash) = win.thumbnail_hash {
                self.known_window_thumbs.insert(win.window_id, thash);
            } else if let Some(&cached_thumb) = self.known_window_thumbs.get(&win.window_id)
                && self.thumbnail_cache.contains(&cached_thumb)
            {
                win.thumbnail_hash = Some(cached_thumb);
            }

            if let Some(hash) = win.icon_hash {
                self.known_window_icons.insert(win.window_id, hash);
                continue;
            }
            if let Some(&cached_hash) = self.known_window_icons.get(&win.window_id)
                && self.icon_cache.contains(&cached_hash)
            {
                win.icon_hash = Some(cached_hash);
            }
        }

        self.known_window_icons
            .retain(|id, _| windows.iter().any(|w| w.window_id == *id));
        self.known_window_thumbs
            .retain(|id, _| windows.iter().any(|w| w.window_id == *id));
        self.last_thumb_capture
            .retain(|id, _| windows.iter().any(|w| w.window_id == *id));
        self.last_thumb_broadcast
            .retain(|id, _| windows.iter().any(|w| w.window_id == *id));

        self.normalize_peer_mru(self.local_peer_id, &mut windows);
        self.aggregator
            .replace_peer_windows(self.local_peer_id, windows.clone());
        if self.overlay.active {
            self.overlay.update_metadata_in_place(&self.aggregator);
        }
        if self.fetching_icons.is_empty() {
            self.fetch_icons(&HashSet::new());
        }

        Ok(ControlMessage::WindowListSnapshot {
            peer_id: self.local_peer_id,
            windows,
        })
    }

    /// Gets the icons of the local windows that have none, except `tried`, on another thread. A
    /// window has to answer for its icon, and one that is still starting takes up to 50 ms for each
    /// of three questions. The caller also moves the mouse.
    fn fetch_icons(&mut self, tried: &HashSet<WindowId>) {
        let wanted: Vec<WindowId> = self
            .aggregator
            .peer_windows(self.local_peer_id)
            .into_iter()
            .filter(|w| w.icon_hash.is_none() && !tried.contains(&w.window_id))
            .map(|w| w.window_id)
            .collect();
        if wanted.is_empty() {
            return;
        }
        let asked = wanted.iter().copied().collect();
        let (window_mgr, tx) = (Arc::clone(&self.window_mgr), self.icons_tx.clone());
        let started = std::thread::Builder::new()
            .name("yestkvm-icons".into())
            .spawn(move || {
                let icons = wanted
                    .into_iter()
                    .filter_map(|id| {
                        let bitmap = window_mgr.extract_icon(id).ok()??;
                        Some((id, encode_icon_blob(&bitmap)))
                    })
                    .collect();
                let _ = tx.send(icons);
            });
        if started.is_ok() {
            self.fetching_icons = asked;
        }
    }

    /// Icons for [`Self::apply_fetched_icons`].
    pub const fn fetched_icons(&self) -> &flume::Receiver<FetchedIcons> {
        &self.icons_rx
    }

    /// Puts icons on their windows. Returns the new window list if that changed it.
    pub fn apply_fetched_icons(&mut self, icons: FetchedIcons) -> Option<ControlMessage> {
        let mut changed = false;
        for (id, blob) in icons {
            let hash = IconCache::compute_hash(&blob);
            if self.aggregator.set_icon_hash(self.local_peer_id, id, hash) {
                self.icon_cache.insert_and_hash(blob);
                self.known_window_icons.insert(id, hash);
                changed = true;
            }
        }
        // Windows that opened in the meantime.
        let tried = std::mem::take(&mut self.fetching_icons);
        self.fetch_icons(&tried);

        if !changed {
            return None;
        }
        if self.overlay.active {
            self.overlay.update_metadata_in_place(&self.aggregator);
        }
        Some(ControlMessage::WindowListSnapshot {
            peer_id: self.local_peer_id,
            windows: self.aggregator.peer_windows(self.local_peer_id),
        })
    }

    /// Incorporates asynchronously captured local window preview blobs and returns newly
    /// decoded RGBA images for local UI push plus an updated `WindowListSnapshot` when hashes changed.
    #[allow(clippy::type_complexity)]
    pub fn apply_local_thumbnails(
        &mut self,
        captured: Vec<(WindowId, Vec<u8>)>,
    ) -> (Vec<([u8; 32], u32, u32, Vec<u8>)>, Option<ControlMessage>) {
        let now = Instant::now();
        let mut loaded = Vec::new();
        let mut changed = false;
        for (win_id, blob) in captured {
            self.last_thumb_capture.insert(win_id, now);
            let hash = IconCache::compute_hash(&blob);
            let prev = self.known_window_thumbs.get(&win_id).copied();
            if prev == Some(hash) {
                continue;
            }
            if prev.is_some()
                && self
                    .last_thumb_broadcast
                    .get(&win_id)
                    .is_some_and(|t| now.saturating_duration_since(*t) < Duration::from_secs(15))
            {
                continue;
            }
            if let Some((w, h, rgba)) = decode_icon_blob(&blob) {
                loaded.push((hash, w, h, rgba));
            }
            self.thumbnail_cache.insert_and_hash(blob);
            self.known_window_thumbs.insert(win_id, hash);
            self.last_thumb_broadcast.insert(win_id, now);
            self.aggregator
                .set_thumbnail_hash(self.local_peer_id, win_id, hash);
            changed = true;
        }

        if !changed {
            return (loaded, None);
        }

        if self.overlay.active {
            self.overlay.update_metadata_in_place(&self.aggregator);
        }
        let snapshot = ControlMessage::WindowListSnapshot {
            peer_id: self.local_peer_id,
            windows: self.aggregator.peer_windows(self.local_peer_id),
        };
        (loaded, Some(snapshot))
    }

    /// Incorporates a remote peer's window list and requests any uncached SHA-256 icons or thumbnails.
    pub fn apply_remote_snapshot(
        &mut self,
        peer_id: PeerId,
        mut windows: Vec<WindowInfo>,
    ) -> Vec<ControlMessage> {
        let mut requests = Vec::new();
        for win in &windows {
            let hashes: [Option<[u8; 32]>; 2] = if self.thumbnails_enabled {
                [win.icon_hash, win.thumbnail_hash]
            } else {
                [win.icon_hash, None]
            };
            for hash in hashes.into_iter().flatten() {
                if !self.icon_cache.contains(&hash)
                    && !self.thumbnail_cache.contains(&hash)
                    && self.requested_icons.insert(hash)
                {
                    requests.push(ControlMessage::IconRequest { hash });
                }
            }
        }

        self.normalize_peer_mru(peer_id, &mut windows);
        self.aggregator.replace_peer_windows(peer_id, windows);
        if self.overlay.active {
            self.overlay.update_metadata_in_place(&self.aggregator);
        }
        requests
    }

    /// Removes remote peer windows on disconnect.
    pub fn remove_peer(&mut self, peer_id: PeerId) {
        self.aggregator.remove_peer(peer_id);
        if self.overlay.active {
            self.overlay.refresh_query(&self.aggregator);
        }
    }

    /// Splits a cached icon or thumbnail blob into bounded `ControlPriority::Bulk` chunks.
    pub fn handle_icon_request(&self, hash: [u8; 32]) -> Vec<ControlMessage> {
        let Some(blob) = self
            .icon_cache
            .get(&hash)
            .or_else(|| self.thumbnail_cache.get(&hash))
        else {
            return Vec::new();
        };
        let total_len = blob.len() as u32;
        blob.chunks(ICON_CHUNK_SIZE)
            .enumerate()
            .map(|(idx, chunk)| ControlMessage::IconChunk {
                hash,
                offset: (idx * ICON_CHUNK_SIZE) as u32,
                total_len,
                data: chunk.to_vec(),
            })
            .collect()
    }

    /// Reassembles incoming `IconChunk`s, verifies SHA-256 integrity, and stores in cache.
    pub fn handle_icon_chunk(
        &mut self,
        hash: [u8; 32],
        offset: u32,
        total_len: u32,
        data: Vec<u8>,
    ) -> Option<(u32, u32, Vec<u8>)> {
        let total_usize = total_len as usize;
        if !(8..=MAX_ICON_BLOB_BYTES).contains(&total_usize) {
            self.pending_icons.remove(&hash);
            self.requested_icons.remove(&hash);
            return None;
        }
        if data.is_empty() || (offset as usize).saturating_add(data.len()) > total_usize {
            return None;
        }

        let transfer = self
            .pending_icons
            .entry(hash)
            .or_insert_with(|| PendingIconTransfer {
                total_len,
                chunks: HashMap::new(),
                received_bytes: 0,
            });
        if transfer.total_len != total_len {
            *transfer = PendingIconTransfer {
                total_len,
                chunks: HashMap::new(),
                received_bytes: 0,
            };
        }

        if let std::collections::hash_map::Entry::Vacant(e) = transfer.chunks.entry(offset) {
            transfer.received_bytes += data.len();
            e.insert(data);
        }

        if transfer.received_bytes < total_usize {
            return None;
        }

        let mut assembled = vec![0u8; total_usize];
        let mut cursor = 0usize;
        while cursor < total_usize {
            let chunk = transfer.chunks.get(&(cursor as u32))?;
            let end = cursor + chunk.len();
            if end > total_usize {
                return None;
            }
            assembled[cursor..end].copy_from_slice(chunk);
            cursor = end;
        }

        self.pending_icons.remove(&hash);
        self.requested_icons.remove(&hash);

        if IconCache::compute_hash(&assembled) != hash {
            tracing::warn!("discarding icon chunk payload with SHA-256 mismatch");
            return None;
        }

        let (width, height, rgba) = decode_icon_blob(&assembled)?;
        let is_thumb = assembled.starts_with(THUMB_MAGIC) || width > 64 || height > 64;
        let stored_hash = if is_thumb {
            self.thumbnail_cache.insert_and_hash(assembled)
        } else {
            self.icon_cache.insert_and_hash(assembled)
        };
        debug_assert_eq!(stored_hash, hash);
        Some((width, height, rgba))
    }

    pub fn get_cached_icon(&self, hash: &[u8; 32]) -> Option<(u32, u32, Vec<u8>)> {
        let blob = self
            .icon_cache
            .get(hash)
            .or_else(|| self.thumbnail_cache.get(hash))?;
        decode_icon_blob(blob)
    }

    /// Executes foreground escalation for a local window and optionally returns its center `(x, y)`.
    pub fn focus_local(
        &self,
        window_id: WindowId,
        warp_cursor: bool,
    ) -> (FocusOutcome, Option<(i32, i32)>) {
        step("bringing a window to the front");
        let outcome = match self.window_mgr.focus_window(window_id) {
            Ok(FocusResult::Focused) => FocusOutcome::Focused,
            Ok(FocusResult::ElevatedDenied) => FocusOutcome::ElevatedDenied,
            Ok(FocusResult::CrossSpacePending) => FocusOutcome::CrossSpacePending,
            Ok(FocusResult::NotFound) | Err(_) => FocusOutcome::NotFound,
        };
        let center = if warp_cursor && outcome == FocusOutcome::Focused {
            self.window_mgr.window_center(window_id).ok().flatten()
        } else {
            None
        };
        (outcome, center)
    }

    pub fn open_overlay(&mut self) {
        self.overlay.open(&self.aggregator);
    }

    pub fn navigate_overlay(&mut self, backward: bool) {
        self.overlay.navigate(backward);
    }

    pub fn push_overlay_char(&mut self, ch: char) {
        self.overlay.push_char(ch, &self.aggregator);
    }

    pub fn backspace_overlay(&mut self) {
        self.overlay.backspace(&self.aggregator);
    }

    pub fn commit_overlay(&mut self) -> Option<WindowInfo> {
        let chosen = self.overlay.commit()?;
        self.bump_window_mru(chosen.peer_id, chosen.window_id);
        Some(chosen)
    }

    pub fn cancel_overlay(&mut self) {
        self.overlay.cancel();
    }

    /// Local viewer windows and the peer window each one shows.
    pub fn set_viewer_sources(&mut self, sources: HashMap<WindowId, (PeerId, WindowId)>) {
        self.viewer_sources = sources;
    }

    pub fn viewer_sources(&self) -> &HashMap<WindowId, (PeerId, WindowId)> {
        &self.viewer_sources
    }

    pub fn set_hidden_windows(&mut self, hidden: HashSet<(PeerId, WindowId)>) {
        self.aggregator.set_hidden(hidden);
    }

    /// One of our own viewer windows being dragged by its title bar.
    pub fn dragged_viewer(&self) -> Option<WindowId> {
        self.window_mgr
            .active_own_drag_window()
            .filter(|id| self.viewer_sources.contains_key(id))
    }

    pub fn active_drag_window(&self) -> Option<WindowId> {
        self.window_mgr.active_drag_window()
    }

    pub fn window_client_rect(&self, window_id: WindowId) -> Option<(i32, i32, i32, i32)> {
        self.window_mgr.window_client_rect(window_id)
    }

    pub fn window_capture_rect(&self, window_id: WindowId) -> Option<(i32, i32, i32, i32)> {
        self.window_mgr.window_capture_rect(window_id)
    }

    pub fn window_manager(&self) -> Arc<dyn WindowManager> {
        Arc::clone(&self.window_mgr)
    }

    pub fn is_foreground_window(&self, window_id: WindowId) -> bool {
        self.window_mgr.is_foreground_window(window_id)
    }

    pub fn cancel_drag_and_clamp(&self, window_id: WindowId) {
        self.window_mgr.cancel_drag_and_clamp(window_id);
    }

    pub fn find_local_window(&self, window_id: WindowId) -> Option<WindowInfo> {
        self.aggregator
            .peer_windows(self.local_peer_id)
            .into_iter()
            .find(|w| w.window_id == window_id)
    }
}

/// Encodes `[width: 4B BE][height: 4B BE][rgba...]` so SHA-256 matches [`IconBitmap::sha256`].
pub fn encode_icon_blob(bitmap: &IconBitmap) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + bitmap.rgba.len());
    out.extend_from_slice(&bitmap.width.to_be_bytes());
    out.extend_from_slice(&bitmap.height.to_be_bytes());
    out.extend_from_slice(&bitmap.rgba);
    out
}

/// Encodes `[b"PNG\x01"][png bytes]` for compact cross-PC thumbnail caching.
pub fn encode_thumbnail_blob(bitmap: &IconBitmap) -> Option<Vec<u8>> {
    let png = crate::clipboard::encode_rgba_png(bitmap.width, bitmap.height, &bitmap.rgba).ok()?;
    let mut out = Vec::with_capacity(THUMB_MAGIC.len() + png.len());
    out.extend_from_slice(THUMB_MAGIC);
    out.extend_from_slice(&png);
    (out.len() <= MAX_ICON_BLOB_BYTES).then_some(out)
}

/// Decodes either PNG-compressed thumbnails or `[width: 4B BE][height: 4B BE][rgba...]`.
pub fn decode_icon_blob(blob: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if let Some(png_bytes) = blob.strip_prefix(THUMB_MAGIC) {
        return crate::clipboard::decode_png_rgba(png_bytes).ok();
    }
    if blob.len() < 8 {
        return None;
    }
    let width = u32::from_be_bytes(blob[0..4].try_into().ok()?);
    let height = u32::from_be_bytes(blob[4..8].try_into().ok()?);
    let rgba = blob[8..].to_vec();
    let expected = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    if rgba.len() != expected {
        return None;
    }
    Some((width, height, rgba))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_window_mgr::WindowMgrError;
    use kvm_window_mgr::mock::MockWindowManager;

    /// Windows that take a while to answer for their icon.
    struct SlowIcons(Arc<MockWindowManager>);

    impl WindowManager for SlowIcons {
        fn list_windows(&self) -> Result<Vec<WindowInfo>, WindowMgrError> {
            self.0.list_windows()
        }
        fn extract_icon(&self, _: WindowId) -> Result<Option<IconBitmap>, WindowMgrError> {
            std::thread::sleep(Duration::from_millis(150));
            Ok(Some(IconBitmap {
                width: 1,
                height: 1,
                rgba: vec![7; 4],
            }))
        }
        fn focus_window(&self, id: WindowId) -> Result<FocusResult, WindowMgrError> {
            self.0.focus_window(id)
        }
    }

    #[test]
    fn a_new_app_does_not_hold_up_the_mouse_until_its_icon_is_there() {
        let peer = PeerId::from_bytes([1u8; 32]);
        let window = |id| WindowInfo {
            peer_id: peer,
            peer_name: "PC-1".into(),
            window_id: WindowId(id),
            app_name: "Paint".into(),
            title: "Untitled".into(),
            icon_hash: None,
            thumbnail_hash: None,
            is_elevated: false,
            last_active_ms: id,
        };
        let windows = Arc::new(MockWindowManager::new(vec![window(1), window(2)]));
        let mut engine =
            UnifiedSwitcherEngine::new(peer, Box::new(SlowIcons(Arc::clone(&windows))));
        let refresh = |engine: &mut UnifiedSwitcherEngine| {
            let start = Instant::now();
            engine.refresh_local_windows().unwrap();
            assert!(start.elapsed() < Duration::from_millis(50), "waited");
        };
        refresh(&mut engine);
        // Opens while the icons of the others are on their way.
        windows.set_windows(vec![window(1), window(2), window(3)]);
        refresh(&mut engine);

        for with_icon in [2, 3] {
            let icons = engine
                .fetched_icons()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            let Some(ControlMessage::WindowListSnapshot { windows, .. }) =
                engine.apply_fetched_icons(icons)
            else {
                panic!("the peer is not told");
            };
            let count = windows.iter().filter(|w| w.icon_hash.is_some()).count();
            assert_eq!((count, windows.len()), (with_icon, 3));
        }
        refresh(&mut engine);
        assert!(engine.fetching_icons.is_empty(), "asked again");
    }

    #[test]
    fn open_overlay_freezes_order_and_selection_across_snapshots() {
        let local_peer = PeerId::from_bytes([1u8; 32]);
        let remote_peer = PeerId::from_bytes([2u8; 32]);
        let mock = MockWindowManager::new(vec![WindowInfo {
            peer_id: local_peer,
            peer_name: "PC-1".into(),
            window_id: WindowId(10),
            app_name: "Code".into(),
            title: "main.rs".into(),
            icon_hash: None,
            thumbnail_hash: None,
            is_elevated: false,
            last_active_ms: 500,
        }]);
        let mut engine = UnifiedSwitcherEngine::new(local_peer, Box::new(mock));
        let _ = engine.refresh_local_windows().unwrap();
        let _ = engine.apply_remote_snapshot(
            remote_peer,
            vec![WindowInfo {
                peer_id: remote_peer,
                peer_name: "PC-2".into(),
                window_id: WindowId(20),
                app_name: "Chrome".into(),
                title: "Docs".into(),
                icon_hash: None,
                thumbnail_hash: None,
                is_elevated: false,
                last_active_ms: 200,
            }],
        );

        engine.open_overlay();
        assert_eq!(engine.overlay().selected_index, 1);
        assert_eq!(engine.overlay().visible_windows[0].window_id, WindowId(10));

        // Remote snapshot arrives with huge wall-clock skew; open overlay must NOT jump.
        let _ = engine.apply_remote_snapshot(
            remote_peer,
            vec![
                WindowInfo {
                    peer_id: remote_peer,
                    peer_name: "PC-2".into(),
                    window_id: WindowId(20),
                    app_name: "Chrome".into(),
                    title: "Docs - Edited".into(),
                    icon_hash: None,
                    thumbnail_hash: None,
                    is_elevated: false,
                    last_active_ms: 9_999_999,
                },
                WindowInfo {
                    peer_id: remote_peer,
                    peer_name: "PC-2".into(),
                    window_id: WindowId(30),
                    app_name: "Notepad".into(),
                    title: "Notes".into(),
                    icon_hash: None,
                    thumbnail_hash: None,
                    is_elevated: false,
                    last_active_ms: 8_888_888,
                },
            ],
        );
        assert_eq!(engine.overlay().selected_index, 1);
        assert_eq!(engine.overlay().visible_windows.len(), 2);
        assert_eq!(engine.overlay().visible_windows[1].title, "Docs - Edited");
    }

    #[test]
    fn normalize_peer_mru_ignores_clock_skew_without_foreground_switch() {
        let local_peer = PeerId::from_bytes([1u8; 32]);
        let remote_peer = PeerId::from_bytes([2u8; 32]);
        let mock = MockWindowManager::new(vec![WindowInfo {
            peer_id: local_peer,
            peer_name: "PC-1".into(),
            window_id: WindowId(1),
            app_name: "Code".into(),
            title: "PC1".into(),
            icon_hash: None,
            thumbnail_hash: None,
            is_elevated: false,
            last_active_ms: 1_000,
        }]);
        let mut engine = UnifiedSwitcherEngine::new(local_peer, Box::new(mock));
        let _ = engine.refresh_local_windows().unwrap();
        let _ = engine.apply_remote_snapshot(
            remote_peer,
            vec![WindowInfo {
                peer_id: remote_peer,
                peer_name: "PC-2".into(),
                window_id: WindowId(2),
                app_name: "Browser".into(),
                title: "PC2".into(),
                icon_hash: None,
                thumbnail_hash: None,
                is_elevated: false,
                last_active_ms: 70_000,
            }],
        );
        // PC1 foreground switched -> gets next_mru_seq() above both initial peers.
        engine.bump_window_mru(local_peer, WindowId(1));

        // PC2 sends unchanged foreground with skewed wall clock +60s later: PC1 stays #1.
        let _ = engine.apply_remote_snapshot(
            remote_peer,
            vec![WindowInfo {
                peer_id: remote_peer,
                peer_name: "PC-2".into(),
                window_id: WindowId(2),
                app_name: "Browser".into(),
                title: "PC2".into(),
                icon_hash: None,
                thumbnail_hash: None,
                is_elevated: false,
                last_active_ms: 130_000,
            }],
        );
        let ordered = engine.aggregator().query("");
        assert_eq!(ordered[0].window_id, WindowId(1));
        assert_eq!(ordered[1].window_id, WindowId(2));
    }
}
