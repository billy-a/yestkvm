//! Lossless refinement of streamed windows. Once part of a window stops changing, its exact pixels
//! are sent as PNG tiles and drawn over the video, so text keeps its own colors and sharp edges
//! instead of the smear H.264 4:2:0 gives it.
//!
//! Every tile has a generation that goes up each time it changes. Video frames carry the
//! generations of the tiles they change, and a lossless tile is only shown while its generation is
//! still the newest one, so pixels sent before a change never cover newer video.

use crate::{EncodedVideoFrame, LatestFrameSlot, StreamCodec};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

/// Tile edge in pixels.
pub const TILE: u32 = 128;
/// How long a tile has to stay the same before its exact pixels are sent.
pub const STILL_FOR: Duration = Duration::from_millis(150);
/// Lossless frames are never cut larger than this, so video never waits long behind one.
const LOSSLESS_FRAME_BUDGET: usize = 256 * 1024;

/// PNG bytes per frame on a network that takes `kbps`: 50 ms of it, as video waits meanwhile.
pub fn frame_budget(kbps: u32) -> usize {
    (kbps as usize / 8 * 50).clamp(16 * 1024, LOSSLESS_FRAME_BUDGET)
}
/// Lossless frames number their own frames with this bit set, so they never share a nonce with
/// video frames.
pub const LOSSLESS_SEQ_BIT: u64 = 1 << 63;
/// How often every exact tile is compared with the window, in case a change was not reported.
pub const RECHECK_EVERY: Duration = Duration::from_secs(1);

/// A tile and the generation it changed to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TileStamp {
    pub index: u32,
    pub generation: u32,
}

/// Exact pixels of one tile, as a PNG.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LosslessTile {
    pub index: u32,
    pub generation: u32,
    pub png: Vec<u8>,
}

/// Payload of a [`crate::StreamCodec::LosslessTiles`] frame.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LosslessTiles {
    pub width: u32,
    pub height: u32,
    pub tiles: Vec<LosslessTile>,
}

/// Merges `newer` into `into`, keeping the highest generation of each tile.
pub fn merge_stamps(into: &mut Vec<TileStamp>, newer: &[TileStamp]) {
    for stamp in newer {
        match into.iter_mut().find(|s| s.index == stamp.index) {
            Some(s) => s.generation = s.generation.max(stamp.generation),
            None => into.push(*stamp),
        }
    }
}

/// Splits a `width` x `height` picture into [`TILE`] sized tiles, row by row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TileGrid {
    pub width: u32,
    pub height: u32,
    cols: u32,
    rows: u32,
}

impl TileGrid {
    pub fn new(width: u32, height: u32) -> Self {
        let (width, height) = (width.max(1), height.max(1));
        Self {
            width,
            height,
            cols: width.div_ceil(TILE),
            rows: height.div_ceil(TILE),
        }
    }

    pub const fn count(&self) -> usize {
        (self.cols * self.rows) as usize
    }

    /// `(x, y, w, h)` of tile `index`; edge tiles are smaller.
    pub fn rect(&self, index: u32) -> (u32, u32, u32, u32) {
        let x = (index % self.cols) * TILE;
        let y = (index / self.cols) * TILE;
        (x, y, TILE.min(self.width - x), TILE.min(self.height - y))
    }

    /// Tiles touched by the rectangle `(left, top, width, height)`, clipped to the picture.
    pub fn tiles_in(&self, rect: (i32, i32, i32, i32)) -> Vec<u32> {
        let (l, t, w, h) = rect;
        let clip = |v: i32, max: u32| v.clamp(0, max as i32) as u32;
        let (x0, y0) = (clip(l, self.width), clip(t, self.height));
        let (x1, y1) = (
            clip(l.saturating_add(w), self.width),
            clip(t.saturating_add(h), self.height),
        );
        if x1 <= x0 || y1 <= y0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        for row in y0 / TILE..=(y1 - 1) / TILE {
            for col in x0 / TILE..=(x1 - 1) / TILE {
                out.push(row * self.cols + col);
            }
        }
        out
    }

    /// Smallest `(x, y, w, h)` that holds all of `tiles`.
    pub fn bounds(&self, tiles: impl IntoIterator<Item = u32>) -> Option<(u32, u32, u32, u32)> {
        let mut out: Option<(u32, u32, u32, u32)> = None;
        for index in tiles {
            let (x, y, w, h) = self.rect(index);
            let (x1, y1) = (x + w, y + h);
            out = Some(match out {
                None => (x, y, x1, y1),
                Some((a, b, c, d)) => (a.min(x), b.min(y), c.max(x1), d.max(y1)),
            });
        }
        out.map(|(x0, y0, x1, y1)| (x0, y0, x1 - x0, y1 - y0))
    }
}

/// Sender side: which tiles changed, and which still need their exact pixels sent.
pub struct TileTracker {
    grid: TileGrid,
    generation: Vec<u32>,
    sent: Vec<u32>,
    changed_at: Vec<Instant>,
    /// What each tile showed when it was last looked at; `None` when it is not known.
    pixels: Vec<Option<Vec<u8>>>,
}

impl TileTracker {
    /// Every tile starts out unknown, at `first_generation`. A tracker that replaces another one
    /// starts after its generations, so the viewer never mistakes new tiles for old ones.
    pub fn new(width: u32, height: u32, now: Instant, first_generation: u32) -> Self {
        let grid = TileGrid::new(width, height);
        Self {
            grid,
            generation: vec![first_generation.max(1); grid.count()],
            sent: vec![0; grid.count()],
            changed_at: vec![now; grid.count()],
            pixels: vec![None; grid.count()],
        }
    }

    /// The first generation for a tracker that replaces this one.
    pub fn next_generation(&self) -> u32 {
        self.generation
            .iter()
            .max()
            .map_or(1, |g| g.saturating_add(1))
    }

    pub const fn grid(&self) -> TileGrid {
        self.grid
    }

    /// Stamps of every tile, for the first frame after a start or size change.
    pub fn all_stamps(&self) -> Vec<TileStamp> {
        (0..self.grid.count() as u32)
            .map(|index| TileStamp {
                index,
                generation: self.generation[index as usize],
            })
            .collect()
    }

    /// Tiles under the rectangles `(left, top, width, height)`; `None` means all of them.
    pub fn tiles_under(&self, rects: Option<&[(i32, i32, i32, i32)]>) -> Vec<u32> {
        let mut tiles: Vec<u32> = match rects {
            None => (0..self.grid.count() as u32).collect(),
            Some(rects) => rects.iter().flat_map(|r| self.grid.tiles_in(*r)).collect(),
        };
        tiles.sort_unstable();
        tiles.dedup();
        tiles
    }

    /// Looks at `tiles` in the tightly packed `bgra`, which covers `region` `(x, y, w, h)` of the
    /// picture. Tiles that show something new are marked changed; their stamps are returned and
    /// go with the next video frame.
    pub fn observe(
        &mut self,
        tiles: &[u32],
        bgra: &[u8],
        region: (u32, u32, u32, u32),
        now: Instant,
    ) -> Vec<TileStamp> {
        let mut stamps = Vec::new();
        for &tile in tiles {
            let i = tile as usize;
            if i >= self.pixels.len() {
                continue;
            }
            let rect = self.grid.rect(tile);
            if let Some(before) = &self.pixels[i]
                && same_pixels(bgra, region, rect, before)
            {
                continue;
            }
            stamps.push(self.bump(i, now));
            self.pixels[i] = tile_pixels(bgra, region, rect);
        }
        stamps
    }

    /// Marks `tiles` changed without looking at them.
    pub fn forget(&mut self, tiles: &[u32], now: Instant) -> Vec<TileStamp> {
        let count = self.pixels.len();
        let mut stamps = Vec::new();
        for &t in tiles.iter().filter(|&&t| (t as usize) < count) {
            self.pixels[t as usize] = None;
            stamps.push(self.bump(t as usize, now));
        }
        stamps
    }

    fn bump(&mut self, i: usize, now: Instant) -> TileStamp {
        self.generation[i] = self.generation[i].wrapping_add(1).max(1);
        self.changed_at[i] = now;
        TileStamp {
            index: i as u32,
            generation: self.generation[i],
        }
    }

    /// Tiles marked changed without being looked at that have not been repainted for
    /// [`STILL_FOR`]. What they show now is what they have shown since.
    pub fn unknown_and_still(&self, now: Instant) -> Vec<u32> {
        (0..self.grid.count())
            .filter(|&i| {
                self.pixels[i].is_none()
                    && now.saturating_duration_since(self.changed_at[i]) >= STILL_FOR
            })
            .map(|i| i as u32)
            .collect()
    }

    /// Takes in what [`Self::unknown_and_still`] tiles show, read after their last repaint, so
    /// they can be sent.
    pub fn settle(&mut self, tiles: &[u32], bgra: &[u8], region: (u32, u32, u32, u32)) {
        for &tile in tiles {
            let i = tile as usize;
            if i < self.pixels.len() && self.pixels[i].is_none() {
                self.pixels[i] = tile_pixels(bgra, region, self.grid.rect(tile));
            }
        }
    }

    /// Tiles whose exact pixels the viewer has or is getting.
    pub fn exact_tiles(&self) -> Vec<u32> {
        (0..self.grid.count())
            .filter(|&i| self.sent[i] == self.generation[i])
            .map(|i| i as u32)
            .collect()
    }

    /// Tiles that have shown the same pixels for [`STILL_FOR`] and were not sent yet, with those
    /// pixels. They count as sent from here on.
    pub fn take_due(&mut self, now: Instant) -> Vec<(TileStamp, Vec<u8>)> {
        let mut due = Vec::new();
        for i in 0..self.grid.count() {
            if self.generation[i] == self.sent[i]
                || now.saturating_duration_since(self.changed_at[i]) < STILL_FOR
            {
                continue;
            }
            let Some(pixels) = &self.pixels[i] else {
                continue;
            };
            self.sent[i] = self.generation[i];
            due.push((
                TileStamp {
                    index: i as u32,
                    generation: self.generation[i],
                },
                pixels.clone(),
            ));
        }
        due
    }
}

/// Whether tile `rect` of the tightly packed `bgra` that covers `region` equals `before`.
fn same_pixels(
    bgra: &[u8],
    region: (u32, u32, u32, u32),
    rect: (u32, u32, u32, u32),
    before: &[u8],
) -> bool {
    let (rx, ry, rw, rh) = region;
    let (x, y, w, h) = rect;
    if x < rx || y < ry || x + w > rx + rw || y + h > ry + rh {
        return false;
    }
    let stride = rw as usize * 4;
    let row_len = w as usize * 4;
    if before.len() != row_len * h as usize {
        return false;
    }
    before.chunks_exact(row_len).enumerate().all(|(n, old)| {
        let start = (y - ry + n as u32) as usize * stride + (x - rx) as usize * 4;
        bgra.get(start..start + row_len) == Some(old)
    })
}

/// Copies tile `rect` out of the tightly packed `bgra` that covers `region` of the picture.
pub fn tile_pixels(
    bgra: &[u8],
    region: (u32, u32, u32, u32),
    rect: (u32, u32, u32, u32),
) -> Option<Vec<u8>> {
    let (rx, ry, rw, rh) = region;
    let (x, y, w, h) = rect;
    if x < rx || y < ry || x + w > rx + rw || y + h > ry + rh {
        return None;
    }
    let stride = rw as usize * 4;
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for row in y - ry..y - ry + h {
        let start = row as usize * stride + (x - rx) as usize * 4;
        out.extend_from_slice(bgra.get(start..start + w as usize * 4)?);
    }
    Some(out)
}

/// Viewer side: which tiles show exact pixels instead of video.
pub struct TileCanvas {
    grid: TileGrid,
    generation: Vec<u32>,
    exact: Vec<bool>,
}

impl TileCanvas {
    pub fn new(width: u32, height: u32) -> Self {
        let grid = TileGrid::new(width, height);
        Self {
            grid,
            generation: vec![0; grid.count()],
            exact: vec![false; grid.count()],
        }
    }

    pub const fn grid(&self) -> TileGrid {
        self.grid
    }

    /// A video frame changed these tiles, so they show video again. Exact pixels of the same
    /// generation may arrive before the video that carries it, and then they stay.
    pub fn on_video(&mut self, changed: &[TileStamp]) {
        for s in changed {
            let i = s.index as usize;
            if i < self.exact.len() && s.generation > self.generation[i] {
                self.generation[i] = s.generation;
                self.exact[i] = false;
            }
        }
    }

    /// Whether the exact pixels of `tile` are the newest for it. Older ones are dropped.
    pub fn accept(&mut self, index: u32, generation: u32) -> bool {
        let i = index as usize;
        if i >= self.exact.len() || generation < self.generation[i] {
            return false;
        }
        self.generation[i] = generation;
        self.exact[i] = true;
        true
    }

    /// `(x, y, w, h)` of every tile that shows exact pixels.
    pub fn exact_rects(&self) -> Vec<(u32, u32, u32, u32)> {
        (0..self.exact.len())
            .filter(|&i| self.exact[i])
            .map(|i| self.grid.rect(i as u32))
            .collect()
    }

    pub fn any_exact(&self) -> bool {
        self.exact.iter().any(|e| *e)
    }
}

/// Encodes the tile at `(x, y, w, h)` of a top-down BGRA picture with `stride` bytes per row.
pub fn encode_tile(
    bgra: &[u8],
    stride: usize,
    rect: (u32, u32, u32, u32),
) -> Result<Vec<u8>, String> {
    let (x, y, w, h) = rect;
    let mut rgb = Vec::with_capacity((w * h * 3) as usize);
    for row in y..y + h {
        let start = row as usize * stride + x as usize * 4;
        let line = bgra
            .get(start..start + w as usize * 4)
            .ok_or("tile is outside the picture")?;
        for px in line.as_chunks::<4>().0 {
            rgb.extend_from_slice(&[px[2], px[1], px[0]]);
        }
    }
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, w, h);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(&rgb).map_err(|e| e.to_string())?;
    writer.finish().map_err(|e| e.to_string())?;
    Ok(out)
}

/// Exact pixels of tiles, tightly packed BGRA, for the refine worker to send.
pub struct TileJob {
    /// Size of the whole picture.
    pub width: u32,
    pub height: u32,
    /// PNG bytes to put in one frame, see [`frame_budget`].
    pub frame_budget: usize,
    pub tiles: Vec<(TileStamp, Vec<u8>)>,
}

/// Encodes and sends tiles on its own thread, one job at a time, so the capture loop does not
/// wait on PNG.
pub struct Refiner {
    jobs: Option<mpsc::Sender<TileJob>>,
    done: mpsc::Receiver<()>,
    busy: bool,
    /// Generations the tiles changed to since the job started.
    changed: Arc<Mutex<HashMap<u32, u32>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Refiner {
    pub fn spawn(slot: Arc<LatestFrameSlot>, stop: Arc<AtomicBool>) -> Result<Self, String> {
        let (jobs_tx, jobs_rx) = mpsc::channel::<TileJob>();
        let (done_tx, done_rx) = mpsc::channel();
        let changed = Arc::new(Mutex::new(HashMap::new()));
        let changed_since = Arc::clone(&changed);
        let thread = std::thread::Builder::new()
            .name("yestkvm-stream-refine".into())
            .spawn(move || {
                let mut seq = 0u64;
                while let Ok(job) = jobs_rx.recv() {
                    run_job(job, &changed_since, &slot, &stop, &mut seq);
                    if done_tx.send(()).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| format!("spawn refine thread: {e}"))?;
        Ok(Self {
            jobs: Some(jobs_tx),
            done: done_rx,
            busy: false,
            changed,
            thread: Some(thread),
        })
    }

    /// Whether the last job is done.
    pub fn idle(&mut self) -> bool {
        if self.busy && self.done.try_recv().is_ok() {
            self.busy = false;
        }
        !self.busy
    }

    /// These tiles show something else now, so what the job has of them is not sent any more.
    pub fn changed(&self, stamps: &[TileStamp]) {
        if self.busy
            && !stamps.is_empty()
            && let Ok(mut changed) = self.changed.lock()
        {
            changed.extend(stamps.iter().map(|s| (s.index, s.generation)));
        }
    }

    pub fn submit(&mut self, job: TileJob) {
        if let Ok(mut changed) = self.changed.lock() {
            changed.clear();
        }
        if let Some(jobs) = &self.jobs
            && jobs.send(job).is_ok()
        {
            self.busy = true;
        }
    }
}

impl Drop for Refiner {
    fn drop(&mut self) {
        self.jobs = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run_job(
    job: TileJob,
    changed: &Mutex<HashMap<u32, u32>>,
    slot: &LatestFrameSlot,
    stop: &AtomicBool,
    seq: &mut u64,
) {
    let grid = TileGrid::new(job.width, job.height);
    let mut batch = Vec::new();
    let mut batch_bytes = 0;
    for (stamp, pixels) in job.tiles {
        let newer = changed
            .lock()
            .is_ok_and(|c| c.get(&stamp.index).is_some_and(|g| *g > stamp.generation));
        if newer {
            continue;
        }
        let (_, _, w, h) = grid.rect(stamp.index);
        let png = match encode_tile(&pixels, w as usize * 4, (0, 0, w, h)) {
            Ok(png) => png,
            Err(err) => {
                tracing::debug!(%err, "tile not sent");
                continue;
            }
        };
        batch_bytes += png.len();
        batch.push(LosslessTile {
            index: stamp.index,
            generation: stamp.generation,
            png,
        });
        if batch_bytes >= job.frame_budget {
            batch_bytes = 0;
            let tiles = std::mem::take(&mut batch);
            if !send_tiles(job.width, job.height, tiles, slot, stop, seq) {
                return;
            }
        }
    }
    if !batch.is_empty() {
        send_tiles(job.width, job.height, batch, slot, stop, seq);
    }
}

/// Sends one lossless frame; `false` when the stream stopped first.
fn send_tiles(
    width: u32,
    height: u32,
    tiles: Vec<LosslessTile>,
    slot: &LatestFrameSlot,
    stop: &AtomicBool,
    seq: &mut u64,
) -> bool {
    let tiles = LosslessTiles {
        width,
        height,
        tiles,
    };
    let Ok(payload) = postcard::to_stdvec(&tiles) else {
        return true;
    };
    *seq += 1;
    let mut frame = EncodedVideoFrame {
        seq: LOSSLESS_SEQ_BIT | *seq,
        pts_us: 0,
        width,
        height,
        flags: 0,
        codec: StreamCodec::LosslessTiles,
        payload,
        changed: Vec::new(),
    };
    loop {
        if stop.load(Ordering::Acquire) || slot.is_closed() {
            return false;
        }
        match slot.push_lossless(frame) {
            Ok(()) => return true,
            Err(back) => frame = back,
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

/// Decodes a tile PNG of `w` x `h` into tightly packed BGRA.
pub fn decode_tile(png_bytes: &[u8], w: u32, h: u32) -> Result<Vec<u8>, String> {
    let decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
    let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
    let info = reader.info();
    if info.width != w || info.height != h || info.color_type != png::ColorType::Rgb {
        return Err("tile does not match its place".into());
    }
    let mut rgb = vec![0u8; reader.output_buffer_size().ok_or("tile too large")?];
    reader.next_frame(&mut rgb).map_err(|e| e.to_string())?;
    let mut bgra = Vec::with_capacity((w * h * 4) as usize);
    for px in rgb.as_chunks::<3>().0.iter().take((w * h) as usize) {
        bgra.extend_from_slice(&[px[2], px[1], px[0], 255]);
    }
    Ok(bgra)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_covers_the_picture_with_smaller_edge_tiles() {
        let grid = TileGrid::new(300, 130);
        assert_eq!(grid.count(), 6);
        assert_eq!(grid.rect(0), (0, 0, 128, 128));
        assert_eq!(grid.rect(2), (256, 0, 44, 128));
        assert_eq!(grid.rect(5), (256, 128, 44, 2));
        assert_eq!(grid.tiles_in((120, 120, 20, 20)), vec![0, 1, 3, 4]);
        assert_eq!(grid.tiles_in((-50, -50, 10, 10)), Vec::<u32>::new());
        assert_eq!(grid.tiles_in((290, 0, 500, 1)), vec![2]);
    }

    fn picture(width: u32, height: u32, seed: u8) -> Vec<u8> {
        (0..width * height * 4)
            .map(|i| (i % 251) as u8 ^ seed)
            .collect()
    }

    #[test]
    fn only_tiles_that_stayed_still_are_sent_and_only_once() {
        let t0 = Instant::now();
        let whole = (0, 0, 256, 128);
        let mut tracker = TileTracker::new(256, 128, t0, 1);
        let first = picture(256, 128, 0);
        let stamps = tracker.observe(&tracker.tiles_under(None), &first, whole, t0);
        assert_eq!(stamps.len(), 2, "first look counts as a change");
        assert!(tracker.take_due(t0).is_empty(), "nothing is still yet");

        let later = t0 + STILL_FOR;
        let due = tracker.take_due(later);
        assert_eq!(due.len(), 2);
        assert_eq!(
            due[0].1,
            tile_pixels(&first, whole, (0, 0, 128, 128)).unwrap()
        );
        assert!(tracker.take_due(later).is_empty(), "sent only once");
        assert_eq!(tracker.exact_tiles(), vec![0, 1]);

        // A blinking caret in tile 1: tile 0 stays exact, tile 1 waits until it is still again.
        let blink = later + Duration::from_millis(10);
        let mut caret = first.clone();
        caret[(10 * 256 + 130) * 4] ^= 0xff;
        let stamps = tracker.observe(&tracker.tiles_under(None), &caret, whole, blink);
        assert_eq!(
            stamps,
            vec![TileStamp {
                index: 1,
                generation: 3
            }]
        );
        assert_eq!(tracker.exact_tiles(), vec![0]);
        assert!(
            tracker
                .take_due(blink + Duration::from_millis(100))
                .is_empty()
        );
        assert_eq!(tracker.take_due(blink + STILL_FOR)[0].0, stamps[0]);
    }

    #[test]
    fn a_repaint_that_changes_nothing_keeps_tiles_still() {
        let t0 = Instant::now();
        let whole = (0, 0, 256, 128);
        let mut tracker = TileTracker::new(256, 128, t0, 1);
        let same = picture(256, 128, 7);
        tracker.observe(&tracker.tiles_under(None), &same, whole, t0);
        for ms in (10..200).step_by(16) {
            let at = t0 + Duration::from_millis(ms);
            assert!(
                tracker
                    .observe(&tracker.tiles_under(None), &same, whole, at)
                    .is_empty()
            );
        }
        assert_eq!(tracker.take_due(t0 + STILL_FOR).len(), 2);
    }

    #[test]
    fn tiles_looked_at_without_their_pixels_count_as_changed() {
        let t0 = Instant::now();
        let mut tracker = TileTracker::new(256, 128, t0, 1);
        let only_left = picture(128, 128, 1);
        let stamps = tracker.observe(&[0, 1], &only_left, (0, 0, 128, 128), t0);
        assert_eq!(stamps.len(), 2);
        let due = tracker.take_due(t0 + STILL_FOR);
        assert_eq!(due.len(), 1, "tile 1 is not known, so it is not sent");
        tracker.forget(&[0], t0 + STILL_FOR);
        assert!(tracker.exact_tiles().is_empty());
        assert!(tracker.take_due(t0 + STILL_FOR * 3).is_empty());

        // Once nothing repaints them, reading them once is enough to send them.
        let quiet = t0 + STILL_FOR * 2;
        assert!(tracker.unknown_and_still(quiet - Duration::from_millis(1)) == vec![1]);
        assert_eq!(tracker.unknown_and_still(quiet), vec![0, 1]);
        let whole = picture(256, 128, 2);
        tracker.settle(&[0, 1], &whole, (0, 0, 256, 128));
        assert!(tracker.unknown_and_still(quiet).is_empty());
        assert_eq!(tracker.take_due(quiet).len(), 2);
    }

    #[test]
    fn viewer_drops_exact_pixels_older_than_the_video() {
        let mut canvas = TileCanvas::new(256, 128);
        canvas.on_video(&[
            TileStamp {
                index: 0,
                generation: 1,
            },
            TileStamp {
                index: 1,
                generation: 1,
            },
        ]);
        assert!(canvas.accept(0, 1));
        assert_eq!(canvas.exact_rects(), vec![(0, 0, 128, 128)]);

        // New video for tile 0 arrives before its exact pixels.
        canvas.on_video(&[TileStamp {
            index: 0,
            generation: 2,
        }]);
        assert!(!canvas.any_exact());
        assert!(!canvas.accept(0, 1), "pixels from before the change");
        assert!(canvas.accept(0, 2));
        assert!(!canvas.accept(9, 1), "outside the picture");

        // Exact pixels can overtake the video frame that announces the same change.
        assert!(canvas.accept(1, 2));
        canvas.on_video(&[TileStamp {
            index: 1,
            generation: 2,
        }]);
        assert_eq!(
            canvas.exact_rects().len(),
            2,
            "same generation keeps the exact pixels"
        );
    }

    #[tokio::test]
    async fn tiles_that_changed_since_are_not_sent() {
        let tile = |index| {
            let stamp = TileStamp {
                index,
                generation: 4,
            };
            (stamp, picture(TILE, TILE, index as u8))
        };
        let job = TileJob {
            width: TILE * 4,
            height: TILE,
            frame_budget: usize::MAX,
            tiles: (0..4).map(tile).collect(),
        };
        // Tile 1 moved on, and what is known of tile 2 is what the job has.
        let changed = Mutex::new(HashMap::from([(1, 5), (2, 4)]));
        let slot = LatestFrameSlot::new();
        run_job(job, &changed, &slot, &AtomicBool::new(false), &mut 0);
        let frame = slot.pop_async().await.unwrap();
        let sent: LosslessTiles = postcard::from_bytes(&frame.payload).unwrap();
        let sent: Vec<_> = sent.tiles.iter().map(|t| t.index).collect();
        assert_eq!(sent, [0, 2, 3]);
    }

    #[test]
    fn stamps_of_a_dropped_frame_carry_over() {
        let mut into = vec![TileStamp {
            index: 3,
            generation: 5,
        }];
        merge_stamps(
            &mut into,
            &[
                TileStamp {
                    index: 3,
                    generation: 4,
                },
                TileStamp {
                    index: 7,
                    generation: 2,
                },
            ],
        );
        assert_eq!(
            into,
            vec![
                TileStamp {
                    index: 3,
                    generation: 5
                },
                TileStamp {
                    index: 7,
                    generation: 2
                }
            ]
        );
    }

    #[test]
    fn tiles_round_trip_bit_exact() {
        let (w, h) = (300u32, 130u32);
        let stride = w as usize * 4 + 8;
        let mut bgra = vec![0u8; stride * h as usize];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let p = y * stride + x * 4;
                bgra[p..p + 4].copy_from_slice(&[(x * 7) as u8, (y * 3) as u8, (x ^ y) as u8, 255]);
            }
        }
        let grid = TileGrid::new(w, h);
        for index in 0..grid.count() as u32 {
            let rect = grid.rect(index);
            let png = encode_tile(&bgra, stride, rect).unwrap();
            let back = decode_tile(&png, rect.2, rect.3).unwrap();
            for row in 0..rect.3 as usize {
                let src = (rect.1 as usize + row) * stride + rect.0 as usize * 4;
                let len = rect.2 as usize * 4;
                assert_eq!(
                    &back[row * len..(row + 1) * len],
                    &bgra[src..src + len],
                    "tile {index} row {row}"
                );
            }
        }
    }
}
