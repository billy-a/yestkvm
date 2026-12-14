use kvm_core::{OverlaySessionState, PeerId, UnifiedWindowAggregator, WindowId, WindowInfo};
use kvm_ipc::OverlayWindowItem;
use kvm_proto::{ControlMessage, FocusOutcome, IconCache};
use kvm_window_mgr::{FocusResult, IconBitmap, WindowManager};
use std::collections::{HashMap, HashSet};

const ICON_CHUNK_SIZE: usize = 16 * 1024;
const MAX_ICON_BLOB_BYTES: usize = 512 * 1024;
const THUMB_MAGIC: &[u8; 4] = b"PNG\x01";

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
    window_mgr: Box<dyn WindowManager>,
    aggregator: UnifiedWindowAggregator,
    icon_cache: IconCache,
    thumbnail_cache: IconCache,
    known_window_icons: HashMap<WindowId, [u8; 32]>,
    known_window_thumbs: HashMap<WindowId, [u8; 32]>,
    pending_icons: HashMap<[u8; 32], PendingIconTransfer>,
    requested_icons: HashSet<[u8; 32]>,
    overlay: OverlaySessionState,
}

impl UnifiedSwitcherEngine {
    pub fn new(local_peer_id: PeerId, window_mgr: Box<dyn WindowManager>) -> Self {
        Self {
            local_peer_id,
            window_mgr,
            aggregator: UnifiedWindowAggregator::new(),
            icon_cache: IconCache::new(256),
            thumbnail_cache: IconCache::new(64),
            known_window_icons: HashMap::new(),
            known_window_thumbs: HashMap::new(),
            pending_icons: HashMap::new(),
            requested_icons: HashSet::new(),
            overlay: OverlaySessionState::new(),
        }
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

    pub fn cursor_pos(&self) -> Option<(i32, i32)> {
        self.window_mgr.cursor_pos()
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
        self.overlay
            .visible_windows
            .iter()
            .map(OverlayWindowItem::from)
            .collect()
    }

    /// Enumerates active local windows, caches any unseen icons via SHA-256, and updates MRU state.
    pub fn refresh_local_windows(&mut self) -> Result<ControlMessage, String> {
        let mut windows = self
            .window_mgr
            .list_windows()
            .map_err(|e| format!("list windows failed: {e}"))?;

        for win in &mut windows {
            win.peer_id = self.local_peer_id;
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
                continue;
            }
            if let Ok(Some(bitmap)) = self.window_mgr.extract_icon(win.window_id) {
                let blob = encode_icon_blob(&bitmap);
                let hash = self.icon_cache.insert_and_hash(blob);
                self.known_window_icons.insert(win.window_id, hash);
                win.icon_hash = Some(hash);
            }
        }

        self.known_window_icons
            .retain(|id, _| windows.iter().any(|w| w.window_id == *id));
        self.known_window_thumbs
            .retain(|id, _| windows.iter().any(|w| w.window_id == *id));

        self.aggregator
            .replace_peer_windows(self.local_peer_id, windows.clone());
        if self.overlay.active {
            self.overlay.refresh_query(&self.aggregator);
        }

        Ok(ControlMessage::WindowListSnapshot {
            peer_id: self.local_peer_id,
            windows,
        })
    }

    /// Incorporates asynchronously captured local window preview blobs and returns newly
    /// decoded RGBA images for local UI push plus an updated `WindowListSnapshot` when hashes changed.
    #[allow(clippy::type_complexity)]
    pub fn apply_local_thumbnails(
        &mut self,
        captured: Vec<(WindowId, Vec<u8>)>,
    ) -> (Vec<([u8; 32], u32, u32, Vec<u8>)>, Option<ControlMessage>) {
        let mut loaded = Vec::new();
        let mut changed = false;
        for (win_id, blob) in captured {
            let hash = IconCache::compute_hash(&blob);
            let prev = self.known_window_thumbs.get(&win_id).copied();
            if prev != Some(hash) {
                if let Some((w, h, rgba)) = decode_icon_blob(&blob) {
                    loaded.push((hash, w, h, rgba));
                }
                self.thumbnail_cache.insert_and_hash(blob);
                self.known_window_thumbs.insert(win_id, hash);
                self.aggregator
                    .set_thumbnail_hash(self.local_peer_id, win_id, hash);
                changed = true;
            }
        }

        if !changed {
            return (loaded, None);
        }

        if self.overlay.active {
            self.overlay.refresh_query(&self.aggregator);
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
        windows: Vec<WindowInfo>,
    ) -> Vec<ControlMessage> {
        let mut requests = Vec::new();
        for win in &windows {
            for hash in [win.icon_hash, win.thumbnail_hash].into_iter().flatten() {
                if !self.icon_cache.contains(&hash)
                    && !self.thumbnail_cache.contains(&hash)
                    && self.requested_icons.insert(hash)
                {
                    requests.push(ControlMessage::IconRequest { hash });
                }
            }
        }

        self.aggregator.replace_peer_windows(peer_id, windows);
        if self.overlay.active {
            self.overlay.refresh_query(&self.aggregator);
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
        if (offset as usize).saturating_add(data.len()) > total_usize {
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
        self.overlay.commit()
    }

    pub fn cancel_overlay(&mut self) {
        self.overlay.cancel();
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
