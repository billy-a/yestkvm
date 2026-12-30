//! High-level sender/receiver window-stream session handles and local loopback self-test.

use crate::{
    ActiveStreamStats, LatestFrameSlot, StreamInputEvent, StreamQualityPreset, StreamSpawnMode,
    StreamTarget, WindowId,
};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::net::TcpStream;

#[cfg(target_os = "windows")]
use crate::{
    DisplayOutputInfo, EncodedVideoFrame, FRAME_FLAG_KEYFRAME, StreamCodec, VideoCodec,
    VideoFrameCipher, align_and_clamp_dimensions,
    rate::{RateControl, send_buffer_bytes},
    read_encrypted_video_frame,
    transport::{limit_send_buffer, write_from_slot},
    tune_video_tcp_stream,
};
#[cfg(target_os = "windows")]
use std::time::{Duration, Instant};

#[cfg(target_os = "windows")]
use crate::win_capture::{WgcWindowCapture, probe_display_outputs as win_probe_display_outputs};
#[cfg(target_os = "windows")]
use crate::win_codec::{
    D3D11VideoColorConverter, MfVideoDecoder, MfVideoEncoder, create_dxgi_device_manager,
};
#[cfg(target_os = "windows")]
use crate::win_viewer::{
    DxgiStreamViewer, SendD3dManager, ViewerControlHandle, close_hwnd,
    spawn_self_test_source_window,
};

/// Diagnostic report returned by `yestkvm stream self-test`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SelfTestReport {
    pub encoder_name: String,
    pub hw_encoder: bool,
    pub width: u32,
    pub height: u32,
    pub frames_encoded: u64,
    pub frames_decoded: u64,
    pub avg_fps: u16,
    pub duration_ms: u64,
}

#[derive(Clone)]
struct SharedStats {
    width: Arc<AtomicU32>,
    height: Arc<AtomicU32>,
    fps: Arc<AtomicU32>,
    frames_processed: Arc<AtomicU64>,
    frames_dropped: Arc<AtomicU64>,
    codec_name: Arc<Mutex<String>>,
}

#[cfg(target_os = "windows")]
impl SharedStats {
    fn new(width: u32, height: u32, codec: &str) -> Self {
        Self {
            width: Arc::new(AtomicU32::new(width)),
            height: Arc::new(AtomicU32::new(height)),
            fps: Arc::new(AtomicU32::new(0)),
            frames_processed: Arc::new(AtomicU64::new(0)),
            frames_dropped: Arc::new(AtomicU64::new(0)),
            codec_name: Arc::new(Mutex::new(codec.to_string())),
        }
    }
}

/// Active outbound window or monitor stream handle (`WGC -> MF encoder -> ChaCha20-Poly1305 TCP`).
pub struct WindowStreamSenderHandle {
    stream_id: u64,
    window_id: WindowId,
    is_display: bool,
    title: String,
    app_name: String,
    bitrate_kbps: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
    keyframe_requested: Arc<AtomicBool>,
    /// A quality change the encode loop has not picked up yet.
    next_quality: Arc<Mutex<Option<StreamQualityPreset>>>,
    slot: Arc<LatestFrameSlot>,
    stats: SharedStats,
    capture_thread: Option<std::thread::JoinHandle<()>>,
    net_task: Option<tokio::task::JoinHandle<()>>,
}

impl WindowStreamSenderHandle {
    /// Starts capturing & streaming `target` (window or monitor) over `tcp_stream` using `stream_key`.
    /// `hevc` says whether the viewer can show HEVC, and may change while the stream runs.
    /// Capture and encoder take a moment and start on their own thread. When they can't, the
    /// reason comes through `on_ended`.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        stream_id: u64,
        target: StreamTarget,
        title: String,
        app_name: String,
        src_w: u32,
        src_h: u32,
        preset: StreamQualityPreset,
        hevc: Arc<AtomicBool>,
        stream_key: [u8; 32],
        tcp_stream: TcpStream,
        on_ended: Option<flume::Sender<(u64, String)>>,
    ) -> Result<Self, String> {
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (
                stream_id, target, title, app_name, src_w, src_h, preset, hevc, stream_key,
                tcp_stream, on_ended,
            );
            Err("Per-window/display capture streaming is only implemented on Windows".into())
        }
        #[cfg(target_os = "windows")]
        {
            tune_video_tcp_stream(&tcp_stream);
            let window_id = match &target {
                StreamTarget::Window(w) => *w,
                StreamTarget::Display { .. } => WindowId(0),
            };
            let is_display = matches!(target, StreamTarget::Display { .. });
            let (max_w, max_h) = preset.max_dimensions();
            let (enc_w, enc_h) = align_and_clamp_dimensions(src_w, src_h, max_w, max_h);
            let target_fps = u32::from(preset.max_fps());
            let bitrate_kbps = preset.bitrate_kbps();

            let stop = Arc::new(AtomicBool::new(false));
            let keyframe_requested = Arc::new(AtomicBool::new(true));
            let next_quality = Arc::new(Mutex::new(None));
            let bitrate_shared = Arc::new(AtomicU32::new(bitrate_kbps));
            let slot = Arc::new(LatestFrameSlot::new());
            let stats = SharedStats::new(enc_w, enc_h, "H.264");
            let quality_cap = Arc::clone(&next_quality);
            let bitrate_cap = Arc::clone(&bitrate_shared);

            let stop_cap = Arc::clone(&stop);
            let kf_cap = Arc::clone(&keyframe_requested);
            let slot_cap = Arc::clone(&slot);
            let stats_cap = stats.clone();
            let ended_cap = on_ended.clone();

            let capture_thread = std::thread::Builder::new()
                .name(format!("yestkvm-stream-enc-{stream_id}"))
                .spawn(move || {
                    let res = run_windows_capture_encode_loop(
                        stream_id,
                        target,
                        enc_w,
                        enc_h,
                        (max_w, max_h),
                        target_fps,
                        bitrate_kbps,
                        stop_cap.clone(),
                        kf_cap,
                        LiveQuality {
                            next: quality_cap,
                            bitrate_kbps: bitrate_cap,
                            hevc,
                        },
                        slot_cap.clone(),
                        stats_cap,
                    );
                    slot_cap.close();
                    if let Err(reason) = res
                        && !stop_cap.load(Ordering::Acquire)
                        && let Some(ref tx) = ended_cap
                    {
                        let _ = tx.send((stream_id, reason));
                    }
                })
                .map_err(|e| format!("spawn stream capture thread: {e}"))?;

            let stop_net = Arc::clone(&stop);
            let slot_net = Arc::clone(&slot);
            let bitrate_net = Arc::clone(&bitrate_shared);
            let ended_net = on_ended;
            let net_task = tokio::spawn(async move {
                let cipher = VideoFrameCipher::new(&stream_key, stream_id, 1);
                let mut stream = tcp_stream;
                let mut reason = "stream finished".to_string();
                let mut buffer = 0;
                while !stop_net.load(Ordering::Acquire) {
                    let Some(frame) = slot_net.pop_async().await else {
                        break;
                    };
                    let wanted = send_buffer_bytes(bitrate_net.load(Ordering::Acquire));
                    if wanted != buffer {
                        buffer = wanted;
                        limit_send_buffer(&stream, buffer);
                    }
                    if let Err(err) = write_from_slot(&mut stream, &cipher, &frame, &slot_net).await
                    {
                        reason = format!("video transport closed: {err}");
                        break;
                    }
                }
                stop_net.store(true, Ordering::Release);
                if let Some(ref tx) = ended_net {
                    let _ = tx.send((stream_id, reason));
                }
            });

            Ok(Self {
                stream_id,
                window_id,
                is_display,
                title,
                app_name,
                bitrate_kbps: bitrate_shared,
                stop,
                keyframe_requested,
                next_quality,
                slot,
                stats,
                capture_thread: Some(capture_thread),
                net_task: Some(net_task),
            })
        }
    }

    pub fn request_keyframe(&self) {
        self.keyframe_requested.store(true, Ordering::Release);
    }

    /// Changes resolution, frame rate and bitrate while the stream runs.
    pub fn set_quality(&self, quality: StreamQualityPreset) {
        if let Ok(mut next) = self.next_quality.lock() {
            *next = Some(quality);
        }
    }

    pub fn stats(&self) -> ActiveStreamStats {
        let codec_name = self
            .stats
            .codec_name
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| "H.264".into());
        ActiveStreamStats {
            stream_id: self.stream_id,
            window_id: self.window_id,
            title: self.title.clone(),
            app_name: self.app_name.clone(),
            outbound: true,
            width: self.stats.width.load(Ordering::Acquire),
            height: self.stats.height.load(Ordering::Acquire),
            fps: self.stats.fps.load(Ordering::Acquire) as u16,
            bitrate_kbps: self.bitrate_kbps.load(Ordering::Acquire),
            frames_processed: self.stats.frames_processed.load(Ordering::Acquire),
            frames_dropped: self.stats.frames_dropped.load(Ordering::Acquire),
            codec_name,
            game_mouse_locked: false,
            is_display: self.is_display,
        }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.slot.close();
        if let Some(h) = self.net_task.take() {
            h.abort();
        }
        if let Some(t) = self.capture_thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for WindowStreamSenderHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Lets the owner of a stream change its quality while the encode loop runs.
#[cfg(target_os = "windows")]
struct LiveQuality {
    next: Arc<Mutex<Option<StreamQualityPreset>>>,
    bitrate_kbps: Arc<AtomicU32>,
    hevc: Arc<AtomicBool>,
}

/// What an encoder is opened for.
#[cfg(target_os = "windows")]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct Setup {
    codec: VideoCodec,
    width: u32,
    height: u32,
    fps: u32,
}

#[cfg(target_os = "windows")]
impl Setup {
    fn open(
        self,
        kbps: u32,
        d3d: Option<&windows::Win32::Media::MediaFoundation::IMFDXGIDeviceManager>,
        hardware: bool,
    ) -> Result<MfVideoEncoder, String> {
        let encoder = MfVideoEncoder::new(
            self.codec,
            self.width,
            self.height,
            self.fps,
            kbps,
            d3d,
            hardware,
        )?;
        encoder.force_keyframe();
        Ok(encoder)
    }
}

/// Opens encoders for one stream, and remembers when HEVC does not work here.
#[cfg(target_os = "windows")]
struct Encoders {
    d3d: Option<SendD3dManager>,
    viewer_has_hevc: Arc<AtomicBool>,
    hevc_works: bool,
    stats: SharedStats,
    /// The next encoder. Opening one takes a third of a second or more, so the one in use goes on
    /// until this is ready.
    opening: Option<(Setup, flume::Receiver<Result<MfVideoEncoder, String>>)>,
}

#[cfg(target_os = "windows")]
impl Encoders {
    /// HEVC looks better at the same bitrate, so it is used when both PCs can.
    fn codec(&self) -> VideoCodec {
        if self.hevc_works && self.viewer_has_hevc.load(Ordering::Acquire) {
            VideoCodec::Hevc
        } else {
            VideoCodec::H264
        }
    }

    /// Opens an encoder right away, H.264 when HEVC does not work.
    fn open(&mut self, setup: Setup, kbps: u32) -> Result<MfVideoEncoder, String> {
        let d3d = self.d3d.as_ref().map(SendD3dManager::as_ref);
        let encoder = match setup.open(kbps, d3d, true) {
            Err(err) if setup.codec == VideoCodec::Hevc => {
                tracing::info!(%err, "no HEVC, using H.264");
                self.hevc_works = false;
                let codec = VideoCodec::H264;
                Setup { codec, ..setup }.open(kbps, d3d, true)?
            }
            opened => opened?,
        };
        self.note(&encoder);
        Ok(encoder)
    }

    /// Opens another encoder after `broken` failed.
    fn replace(
        &mut self,
        broken: &MfVideoEncoder,
        setup: Setup,
        kbps: u32,
    ) -> Result<MfVideoEncoder, String> {
        let codec = VideoCodec::H264;
        let setup = Setup { codec, ..setup };
        if broken.codec() == VideoCodec::Hevc {
            self.hevc_works = false;
            return self.open(setup, kbps);
        }
        let encoder = setup.open(kbps, None, false)?;
        self.note(&encoder);
        Ok(encoder)
    }

    /// Opens an encoder on another thread. Returns it when it is ready, so call this until then.
    fn prepare(&mut self, setup: Setup, kbps: u32) -> Result<Option<MfVideoEncoder>, String> {
        let Some((opening, ready)) = &self.opening else {
            let (tx, rx) = flume::bounded(1);
            let d3d = self.d3d.clone();
            std::thread::Builder::new()
                .name("yestkvm-stream-open".into())
                .spawn(move || {
                    let d3d = d3d.as_ref().map(SendD3dManager::as_ref);
                    let _ = tx.send(setup.open(kbps, d3d, true));
                })
                .map_err(|e| format!("spawn encoder thread: {e}"))?;
            self.opening = Some((setup, rx));
            return Ok(None);
        };
        let opened = match ready.try_recv() {
            Err(flume::TryRecvError::Empty) => return Ok(None),
            Err(flume::TryRecvError::Disconnected) => Err("the encoder thread ended".into()),
            Ok(opened) => opened,
        };
        let opening = *opening;
        self.opening = None;
        match opened {
            Err(err) if opening.codec == VideoCodec::Hevc => {
                tracing::info!(%err, "no HEVC, using H.264");
                self.hevc_works = false;
                Ok(None)
            }
            // The window changed again in the meantime.
            _ if opening != setup => Ok(None),
            Err(err) => Err(err),
            Ok(encoder) => {
                encoder.set_bitrate(kbps);
                self.note(&encoder);
                Ok(Some(encoder))
            }
        }
    }

    fn note(&self, encoder: &MfVideoEncoder) {
        if let Ok(mut name) = self.stats.codec_name.lock() {
            let codec = encoder.codec().name();
            *name = if encoder.is_hardware() {
                format!("{codec} HW ({})", encoder.encoder_name())
            } else {
                format!("{codec} SW")
            };
        }
    }
}

/// Longest a look at repainted tiles may take before big repaints are no longer compared.
#[cfg(target_os = "windows")]
const LOOK_BUDGET: Duration = Duration::from_millis(6);

/// The most time between two frames as far as the encoder knows.
#[cfg(target_os = "windows")]
const LONGEST_STEP: Duration = Duration::from_millis(33);

/// How often to look whether the network is ready for a picture that waits.
#[cfg(target_os = "windows")]
const HELD_BACK_POLL: Duration = Duration::from_millis(2);

/// How long a viewer waits for a picture before it asks for H.264 instead of HEVC.
#[cfg(target_os = "windows")]
const HEVC_PATIENCE: Duration = Duration::from_secs(2);

#[cfg(target_os = "windows")]
#[allow(clippy::too_many_arguments)]
fn run_windows_capture_encode_loop(
    _stream_id: u64,
    target: StreamTarget,
    enc_w: u32,
    enc_h: u32,
    max_dims: (u32, u32),
    target_fps: u32,
    bitrate_kbps: u32,
    stop: Arc<AtomicBool>,
    keyframe_requested: Arc<AtomicBool>,
    live: LiveQuality,
    slot: Arc<LatestFrameSlot>,
    stats: SharedStats,
) -> Result<(), String> {
    let cap_res = match &target {
        StreamTarget::Window(wid) => WgcWindowCapture::open(wid.0),
        StreamTarget::Display { monitor_id, .. } => WgcWindowCapture::open_monitor(monitor_id),
    };
    let mut cap = cap_res?;
    let mut conv =
        D3D11VideoColorConverter::new(cap.d3d11_device().clone(), cap.d3d11_context().clone());
    let mut encoders = Encoders {
        d3d: create_dxgi_device_manager(cap.d3d11_device())
            .ok()
            .map(SendD3dManager),
        viewer_has_hevc: live.hevc,
        hevc_works: true,
        stats: stats.clone(),
        opening: None,
    };
    let mut current = Setup {
        codec: encoders.codec(),
        width: enc_w,
        height: enc_h,
        fps: target_fps,
    };
    let mut encoder = encoders.open(current, bitrate_kbps)?;
    current.codec = encoder.codec();

    let (mut max_dims, mut target_fps) = (max_dims, target_fps);
    let frame_interval = |fps: u32| Duration::from_micros(1_000_000 / u64::from(fps.max(1)));
    let mut interval = frame_interval(target_fps);
    let (mut enc_w, mut enc_h) = (enc_w, enc_h);
    // The size to encode at, which the encoder follows a moment later.
    let mut size = (enc_w, enc_h);
    let mut resize_pending: Option<((u32, u32), Instant)> = None;
    let start = Instant::now();
    let mut seq = 1u64;
    let mut fps_window_start = Instant::now();
    let mut fps_frames = 0u32;
    let mut last_frame = None;
    // A newer picture than the last one sent is waiting for the network.
    let mut held_back = false;
    let mut rate = RateControl::new(bitrate_kbps, Instant::now());
    let mut last_encode_at = Instant::now();
    let (mut encoder_time, mut last_encoded) = (Duration::ZERO, Instant::now());
    let mut frames_encoded = 0u64;
    // Lossless refinement: still tiles are read back and sent as PNG next to the video.
    let mut tracker: Option<crate::refine::TileTracker> = None;
    let mut changed_tiles: Vec<crate::refine::TileStamp> = Vec::new();
    let mut refiner = crate::refine::Refiner::spawn(Arc::clone(&slot), Arc::clone(&stop))?;
    let mut last_recheck = Instant::now();
    // Comparing tiles costs a readback per frame. When that gets slow, big repaints count as
    // changes without a look, and the tiles are read once they stop being repainted.
    let mut slow_look = false;

    while !stop.load(Ordering::Acquire) {
        let iter_start = Instant::now();
        let wait = if held_back { HELD_BACK_POLL } else { interval };
        let acquired = cap.wait_and_acquire_frame(wait)?;
        let fresh = acquired.is_some() || held_back;
        let (bgra_tex, src_w, src_h) = if let Some(frame) = acquired {
            last_frame = Some(frame.clone());
            frame
        } else {
            if cap.is_closed() {
                return Err("target window closed".into());
            }
            // Keep static windows responsive on connect (prime decoder DPB + low-rate keepalive).
            let should_repeat = last_frame.is_some()
                && (held_back
                    || (frames_encoded < 4 && last_encode_at.elapsed() >= interval)
                    || last_encode_at.elapsed() >= Duration::from_millis(250));
            if should_repeat && let Some(prev) = last_frame.clone() {
                prev
            } else {
                continue;
            }
        };

        let now = Instant::now();
        if rate.due(now)
            && let Some(kbps) = rate.update(now, slot.take_use())
        {
            tracing::debug!(kbps, "bitrate follows the network");
            encoder.set_bitrate(kbps);
            live.bitrate_kbps.store(kbps, Ordering::Release);
        }
        if !slot.ready() {
            held_back |= fresh;
            continue;
        }
        held_back = false;
        last_encode_at = now;

        let changed = live.next.lock().ok().and_then(|mut next| next.take());
        if let Some(quality) = changed {
            max_dims = quality.max_dimensions();
            target_fps = u32::from(quality.max_fps());
            rate.set_most(quality.bitrate_kbps());
            interval = frame_interval(target_fps);
            size = align_and_clamp_dimensions(src_w, src_h, max_dims.0, max_dims.1);
            resize_pending = None;
            encoder.set_bitrate(rate.kbps());
            live.bitrate_kbps.store(rate.kbps(), Ordering::Release);
            tracing::info!(%quality, ?size, "stream quality changed");
        }

        // Follow resolution changes once the new size has settled, so a live window drag
        // does not open an encoder on every frame.
        let wanted = align_and_clamp_dimensions(src_w, src_h, max_dims.0, max_dims.1);
        if wanted == size {
            resize_pending = None;
        } else {
            match resize_pending {
                Some((settled, since))
                    if settled == wanted && since.elapsed() >= Duration::from_millis(300) =>
                {
                    size = wanted;
                    resize_pending = None;
                }
                Some((settled, _)) if settled == wanted => {}
                _ => resize_pending = Some((wanted, Instant::now())),
            }
        }

        // The viewer can say at any time whether it shows HEVC.
        let next = Setup {
            codec: encoders.codec(),
            width: size.0,
            height: size.1,
            fps: target_fps,
        };
        if next != current
            && let Some(ready) = encoders.prepare(next, rate.kbps())?
        {
            let old = std::mem::replace(&mut encoder, ready);
            std::thread::spawn(move || drop(old));
            current = next;
            (enc_w, enc_h) = size;
            stats.width.store(enc_w, Ordering::Release);
            stats.height.store(enc_h, Ordering::Release);
        }

        // Tiles map to the window only while the video is the window cropped, not scaled.
        let now = Instant::now();
        let refinable = crate::encode_source_size(src_w, src_h, enc_w, enc_h) == (enc_w, enc_h);
        let tiles = match &mut tracker {
            Some(t) if t.grid().width == enc_w && t.grid().height == enc_h => t,
            _ => {
                let first = tracker.as_ref().map_or(1, |t| t.next_generation());
                let t = tracker.insert(crate::refine::TileTracker::new(enc_w, enc_h, now, first));
                changed_tiles = t.all_stamps();
                refiner.changed(&changed_tiles);
                t
            }
        };
        if fresh {
            // Windows reports what was repainted, which is often far more than what changed, so
            // repainted tiles are compared with what they showed before.
            let dirty = cap.take_dirty_regions();
            let repainted = tiles.tiles_under(dirty.as_deref());
            let mut stamps = Vec::new();
            if refinable {
                let recheck = last_recheck.elapsed() >= crate::refine::RECHECK_EVERY;
                let skip = slow_look && !recheck && repainted.len() * 2 >= tiles.grid().count();
                let mut under = if skip {
                    stamps = tiles.forget(&repainted, now);
                    Vec::new()
                } else {
                    repainted
                };
                if recheck {
                    last_recheck = now;
                    under.extend(tiles.exact_tiles());
                    under.sort_unstable();
                    under.dedup();
                }
                // A frame can report no change at all, or only in the odd pixel the video cuts.
                if let Some(region) = tiles.grid().bounds(under.iter().copied()) {
                    let look = Instant::now();
                    match cap.read_bgra_region(&bgra_tex, region) {
                        Ok(bgra) => {
                            stamps.extend(tiles.observe(&under, &bgra, region, now));
                            if !skip {
                                slow_look = look.elapsed() > LOOK_BUDGET;
                            }
                        }
                        Err(_) => stamps = tiles.forget(&tiles.tiles_under(None), now),
                    }
                }
            } else {
                stamps = tiles.forget(&tiles.tiles_under(None), now);
            }
            refiner.changed(&stamps);
            crate::refine::merge_stamps(&mut changed_tiles, &stamps);
        }
        if refinable {
            let unknown = tiles.unknown_and_still(now);
            if let Some(region) = tiles.grid().bounds(unknown.iter().copied())
                && let Ok(bgra) = cap.read_bgra_region(&bgra_tex, region)
            {
                tiles.settle(&unknown, &bgra, region);
            }
        }

        let need_cpu = !encoder.uses_d3d_samples();
        let (nv12_tex, nv12_cpu) =
            conv.convert_bgra_to_nv12(&bgra_tex, src_w, src_h, enc_w, enc_h, need_cpu)?;

        if keyframe_requested.swap(false, Ordering::AcqRel) {
            encoder.force_keyframe();
        }
        let elapsed_us = start.elapsed().as_micros() as u64;
        // Encoders give a frame as many bytes as fit in the time since the last one. After a pause
        // that is a huge frame, which on a slow network makes the next pause just as long.
        encoder_time += now
            .duration_since(last_encoded)
            .clamp(interval / 2, LONGEST_STEP.max(interval));
        last_encoded = now;
        let pts_hns = (encoder_time.as_micros() as i64).saturating_mul(10);

        let mut encoded = encoder.encode(Some(&nv12_tex), nv12_cpu.as_deref(), pts_hns);
        // First H.264 instead of HEVC, then the processor instead of the graphics card.
        for _ in 0..2 {
            let Err(err) = &encoded else {
                break;
            };
            if !encoder.is_hardware() {
                break;
            }
            tracing::warn!(%err, encoder = %encoder.encoder_name(), "encoder failed, using another");
            encoder = encoders.replace(&encoder, current, rate.kbps())?;
            current.codec = encoder.codec();
            let (nv12_tex, nv12_cpu) =
                conv.convert_bgra_to_nv12(&bgra_tex, src_w, src_h, enc_w, enc_h, true)?;
            encoded = encoder.encode(Some(&nv12_tex), nv12_cpu.as_deref(), pts_hns);
        }
        let packets = encoded?;

        for (payload, is_idr) in packets {
            let flags = if is_idr { FRAME_FLAG_KEYFRAME } else { 0 };
            let frame = EncodedVideoFrame {
                seq,
                pts_us: elapsed_us,
                width: enc_w,
                height: enc_h,
                flags,
                codec: encoder.codec().stream_codec(),
                payload,
                changed: std::mem::take(&mut changed_tiles),
            };
            seq = seq.saturating_add(1);
            frames_encoded += 1;
            stats.frames_processed.fetch_add(1, Ordering::Relaxed);
            fps_frames += 1;
            if slot.push(frame) {
                stats.frames_dropped.fetch_add(1, Ordering::Relaxed);
                keyframe_requested.store(true, Ordering::Release);
            }
        }

        if refinable && refiner.idle() && !slot.lossless_waiting() {
            let due = tiles.take_due(now);
            if !due.is_empty() {
                refiner.submit(crate::refine::TileJob {
                    width: enc_w,
                    height: enc_h,
                    frame_budget: crate::refine::frame_budget(rate.kbps()),
                    tiles: due,
                });
            }
        }

        if fps_window_start.elapsed() >= Duration::from_secs(1) {
            stats.fps.store(fps_frames, Ordering::Release);
            fps_frames = 0;
            fps_window_start = Instant::now();
        }

        let spent = iter_start.elapsed();
        if spent < interval {
            std::thread::sleep(interval - spent);
        }
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn show_exact_tiles(exact: &crate::win_viewer::ExactTiles, pkt: &EncodedVideoFrame) {
    let Ok(tiles) = postcard::from_bytes::<crate::refine::LosslessTiles>(&pkt.payload) else {
        return;
    };
    let grid = crate::refine::TileGrid::new(tiles.width, tiles.height);
    let decoded = tiles
        .tiles
        .into_iter()
        .filter(|t| (t.index as usize) < grid.count())
        .filter_map(|t| {
            let (_, _, w, h) = grid.rect(t.index);
            let bgra = crate::refine::decode_tile(&t.png, w, h).ok()?;
            Some((t.index, t.generation, bgra))
        })
        .collect();
    exact.show(tiles.width, tiles.height, decoded);
}

/// What a viewer needs from the PC that streams to it.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ViewerRequest {
    /// A whole picture on this stream, because one could not be decoded.
    Keyframe(u64),
    /// No HEVC any more, because it does not decode here.
    NoHevc,
}

#[cfg(target_os = "windows")]
fn open_decoder(
    codec: VideoCodec,
    width: u32,
    height: u32,
    d3d: &windows::Win32::Media::MediaFoundation::IMFDXGIDeviceManager,
) -> Result<MfVideoDecoder, String> {
    let decoder = MfVideoDecoder::new(codec, width, height, Some(d3d));
    match codec {
        VideoCodec::H264 => decoder.or_else(|_| MfVideoDecoder::new(codec, width, height, None)),
        // On the processor every picture of HEVC comes one picture late.
        VideoCodec::Hevc => decoder.and_then(|d| {
            if d.on_gpu() {
                Ok(d)
            } else {
                Err("the graphics card does not decode HEVC".into())
            }
        }),
    }
}

#[cfg(target_os = "windows")]
fn note_decoder(stats: &SharedStats, decoder: &MfVideoDecoder) {
    if let Ok(mut name) = stats.codec_name.lock() {
        let place = if decoder.on_gpu() { "DXVA" } else { "CPU" };
        *name = format!("{} {place}", decoder.codec().name());
    }
}

/// Active inbound window or monitor stream handle (`ChaCha20-Poly1305 TCP -> MF Decoder -> DXGI Viewer`).
pub struct WindowStreamReceiverHandle {
    stream_id: u64,
    window_id: WindowId,
    is_display: bool,
    title: String,
    app_name: String,
    bitrate_kbps: u32,
    stop: Arc<AtomicBool>,
    game_locked: Arc<AtomicBool>,
    #[cfg(target_os = "windows")]
    viewer_control: ViewerControlHandle,
    stats: SharedStats,
    input_rx: Mutex<Option<flume::Receiver<StreamInputEvent>>>,
    decode_thread: Option<std::thread::JoinHandle<()>>,
    net_task: Option<tokio::task::JoinHandle<()>>,
    #[cfg(all(test, target_os = "windows"))]
    exact: crate::win_viewer::ExactTiles,
}

impl WindowStreamReceiverHandle {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        stream_id: u64,
        window_id: WindowId,
        is_display: bool,
        spawn_mode: StreamSpawnMode,
        title: String,
        app_name: String,
        width: u32,
        height: u32,
        bitrate_kbps: u32,
        stream_key: [u8; 32],
        tcp_stream: TcpStream,
        request_tx: Option<flume::Sender<ViewerRequest>>,
        on_ended: Option<flume::Sender<(u64, String)>>,
    ) -> Result<Self, String> {
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (
                stream_id,
                window_id,
                is_display,
                spawn_mode,
                title,
                app_name,
                width,
                height,
                bitrate_kbps,
                stream_key,
                tcp_stream,
                request_tx,
                on_ended,
            );
            Err("Per-window/display DXGI stream viewer is only implemented on Windows".into())
        }
        #[cfg(target_os = "windows")]
        {
            tune_video_tcp_stream(&tcp_stream);
            let viewer_title = if is_display {
                format!(
                    "{title} | Yest KVM Remote Display Viewer (F11 fullscreen, Ctrl+Alt+D close)"
                )
            } else {
                format!("{title} ({app_name}) | Yest KVM Streamed Window (Ctrl+Alt+G lock)")
            };
            let viewer =
                DxgiStreamViewer::open(viewer_title, width, height, spawn_mode, is_display)?;
            let viewer_control = viewer.control_handle();
            let viewer_closed = viewer.closed_flag();
            let input_rx = viewer.take_input_receiver();
            let d3d_mgr = viewer.d3d_manager().clone();

            let stop = Arc::new(AtomicBool::new(false));
            let game_locked = Arc::new(AtomicBool::new(false));
            let stats = SharedStats::new(width, height, "H.264");
            let (decode_tx, decode_rx) = flume::bounded::<EncodedVideoFrame>(16);

            let stop_dec = Arc::clone(&stop);
            let locked_dec = Arc::clone(&game_locked);
            let stats_dec = stats.clone();
            let title_base = if is_display {
                title.clone()
            } else {
                format!("{title} ({app_name})")
            };
            let ended_dec = on_ended.clone();

            let (dec_init_tx, dec_init_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);

            // Exact tiles are PNG, decoded on their own thread so video never waits on them.
            let exact_tiles = viewer.exact_tiles();
            #[cfg(test)]
            let exact_for_test = exact_tiles.clone();
            let (tiles_tx, tiles_rx) = flume::unbounded::<EncodedVideoFrame>();
            std::thread::Builder::new()
                .name(format!("yestkvm-stream-tiles-{stream_id}"))
                .spawn(move || {
                    while let Ok(pkt) = tiles_rx.recv() {
                        show_exact_tiles(&exact_tiles, &pkt);
                    }
                })
                .map_err(|e| format!("spawn stream tile thread: {e}"))?;

            let decode_thread = std::thread::Builder::new()
                .name(format!("yestkvm-stream-dec-{stream_id}"))
                .spawn(move || {
                    let d3d = d3d_mgr.as_ref();
                    let request = |what| {
                        if let Some(tx) = &request_tx {
                            let _ = tx.send(what);
                        }
                    };
                    let mut dec = match open_decoder(VideoCodec::H264, width, height, d3d) {
                        Ok(d) => {
                            note_decoder(&stats_dec, &d);
                            let _ = dec_init_tx.send(Ok(()));
                            d
                        }
                        Err(err) => {
                            let _ = dec_init_tx.send(Err(err));
                            return;
                        }
                    };

                    let mut fps_start = Instant::now();
                    let mut fps_count = 0u32;
                    let mut err_streak = 0u32;
                    // Packets since the last picture, and when the first of them came.
                    let mut without_picture = (0u32, Instant::now());
                    let mut hevc_fails = false;
                    while !stop_dec.load(Ordering::Acquire) && !viewer.is_closed() {
                        locked_dec.store(viewer.is_game_locked(), Ordering::Release);
                        let pkt = match decode_rx.recv_timeout(Duration::from_millis(40)) {
                            Ok(p) => p,
                            Err(flume::RecvTimeoutError::Timeout) => continue,
                            Err(flume::RecvTimeoutError::Disconnected) => break,
                        };
                        if pkt.codec == StreamCodec::LosslessTiles {
                            let _ = tiles_tx.send(pkt);
                            continue;
                        }
                        let Some(codec) = pkt.codec.video() else {
                            continue;
                        };
                        stats_dec.width.store(pkt.width, Ordering::Release);
                        stats_dec.height.store(pkt.height, Ordering::Release);
                        viewer.video_changed_tiles(pkt.width, pkt.height, &pkt.changed);
                        if codec == VideoCodec::Hevc && hevc_fails {
                            // Sent before the other PC knew.
                            continue;
                        }
                        if codec != dec.codec() {
                            match open_decoder(codec, pkt.width, pkt.height, d3d) {
                                Ok(new) => dec = new,
                                Err(err) if codec == VideoCodec::Hevc => {
                                    tracing::warn!(stream_id, %err, "no HEVC here");
                                    hevc_fails = true;
                                    crate::win_codec::hevc_failed();
                                    request(ViewerRequest::NoHevc);
                                    continue;
                                }
                                Err(err) => {
                                    tracing::error!(stream_id, %err, "no decoder");
                                    break;
                                }
                            }
                            note_decoder(&stats_dec, &dec);
                            err_streak = 0;
                            without_picture.0 = 0;
                        }
                        if without_picture.0 == 0 {
                            without_picture.1 = Instant::now();
                        }
                        without_picture.0 += 1;
                        match dec.decode(&pkt.payload, (pkt.pts_us as i64).saturating_mul(10)) {
                            Ok(frames) => {
                                err_streak = 0;
                                for f in frames {
                                    without_picture.0 = 0;
                                    if viewer.present_frame(&f).is_err() {
                                        stop_dec.store(true, Ordering::Release);
                                        break;
                                    }
                                    stats_dec.frames_processed.fetch_add(1, Ordering::Relaxed);
                                    fps_count += 1;
                                }
                            }
                            Err(_) => {
                                err_streak += 1;
                                if err_streak == 1 || err_streak.is_multiple_of(15) {
                                    dec.flush();
                                    request(ViewerRequest::Keyframe(stream_id));
                                }
                            }
                        }
                        if codec == VideoCodec::Hevc
                            && without_picture.0 >= 8
                            && without_picture.1.elapsed() >= HEVC_PATIENCE
                        {
                            tracing::warn!(stream_id, "HEVC shows no picture here");
                            hevc_fails = true;
                            crate::win_codec::hevc_failed();
                            request(ViewerRequest::NoHevc);
                        }

                        if fps_start.elapsed() >= Duration::from_secs(1) {
                            stats_dec.fps.store(fps_count, Ordering::Release);
                            let lock_hint = if is_display {
                                if viewer.is_fullscreen() {
                                    "F11: Windowed · Ctrl+Alt+D: Close"
                                } else {
                                    "F11: Fullscreen · Ctrl+Alt+D: Close"
                                }
                            } else if viewer.is_game_locked() {
                                "MOUSE LOCKED [Ctrl+Alt+G]"
                            } else {
                                "Ctrl+Alt+G: Mouse Lock · F11: Fullscreen"
                            };
                            viewer.set_title(format!(
                                "{title_base} | {fps_count} fps · {} · {lock_hint}",
                                dec.codec().name()
                            ));
                            fps_count = 0;
                            fps_start = Instant::now();
                        }
                    }

                    stop_dec.store(true, Ordering::Release);
                    if let Some(ref tx) = ended_dec {
                        let _ = tx.send((stream_id, "viewer closed".into()));
                    }
                })
                .map_err(|e| format!("spawn stream decoder thread: {e}"))?;

            dec_init_rx
                .recv()
                .map_err(|_| "decoder thread exited during startup".to_string())??;

            let stop_net = Arc::clone(&stop);
            let ended_net = on_ended;
            let net_task = tokio::spawn(async move {
                let cipher = VideoFrameCipher::new(&stream_key, stream_id, 1);
                let mut stream = tcp_stream;
                let mut reason = "stream closed".to_string();
                while !stop_net.load(Ordering::Acquire) && !viewer_closed.load(Ordering::Acquire) {
                    match read_encrypted_video_frame(&mut stream, &cipher).await {
                        Ok(Some(pkt)) => {
                            if decode_tx.send_async(pkt).await.is_err() {
                                break;
                            }
                        }
                        Ok(None) => break,
                        Err(err) => {
                            reason = format!("video read error: {err}");
                            break;
                        }
                    }
                }
                stop_net.store(true, Ordering::Release);
                if let Some(ref tx) = ended_net {
                    let _ = tx.send((stream_id, reason));
                }
            });

            Ok(Self {
                stream_id,
                window_id,
                is_display,
                title,
                app_name,
                bitrate_kbps,
                stop,
                game_locked,
                viewer_control,
                stats,
                input_rx: Mutex::new(input_rx),
                decode_thread: Some(decode_thread),
                net_task: Some(net_task),
                #[cfg(test)]
                exact: exact_for_test,
            })
        }
    }

    /// Sets the taskbar and title bar icons, and gives the viewer its own taskbar button.
    pub fn set_icons(&self, taskbar: crate::ViewerIcon, title: crate::ViewerIcon) {
        #[cfg(target_os = "windows")]
        self.viewer_control.set_icons(taskbar, title);
        #[cfg(not(target_os = "windows"))]
        let _ = (taskbar, title);
    }

    /// Shows the cursor the app has on the PC that runs it.
    pub fn set_cursor(&self, cursor: kvm_core::StreamCursor) {
        #[cfg(target_os = "windows")]
        self.viewer_control.set_cursor(cursor);
        #[cfg(not(target_os = "windows"))]
        let _ = cursor;
    }

    /// Local window showing this stream.
    pub fn viewer_window(&self) -> Option<WindowId> {
        #[cfg(target_os = "windows")]
        {
            Some(self.viewer_control.window())
                .filter(|w| *w != 0)
                .map(WindowId)
        }
        #[cfg(not(target_os = "windows"))]
        {
            None
        }
    }

    pub fn finish_drag_follow(&self) {
        #[cfg(target_os = "windows")]
        self.viewer_control.finish_drag_follow();
    }

    pub fn exit_fullscreen(&self) {
        #[cfg(target_os = "windows")]
        self.viewer_control.exit_fullscreen();
    }

    pub fn take_input_receiver(&self) -> Option<flume::Receiver<StreamInputEvent>> {
        self.input_rx.lock().ok().and_then(|mut g| g.take())
    }

    pub fn stats(&self) -> ActiveStreamStats {
        let codec_name = self
            .stats
            .codec_name
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| "H.264".into());
        ActiveStreamStats {
            stream_id: self.stream_id,
            window_id: self.window_id,
            title: self.title.clone(),
            app_name: self.app_name.clone(),
            outbound: false,
            width: self.stats.width.load(Ordering::Acquire),
            height: self.stats.height.load(Ordering::Acquire),
            fps: self.stats.fps.load(Ordering::Acquire) as u16,
            bitrate_kbps: self.bitrate_kbps,
            frames_processed: self.stats.frames_processed.load(Ordering::Acquire),
            frames_dropped: self.stats.frames_dropped.load(Ordering::Acquire),
            codec_name,
            game_mouse_locked: self.game_locked.load(Ordering::Acquire),
            is_display: self.is_display,
        }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.net_task.take() {
            h.abort();
        }
        if let Some(t) = self.decode_thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for WindowStreamReceiverHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Runs a real end-to-end local WGC -> MF H.264 -> encrypted TCP loopback -> MF Decode -> DXGI
/// SwapChain self-test on Windows.
pub fn run_local_loopback_self_test(
    target_hwnd: Option<u64>,
    duration_ms: u64,
) -> Result<SelfTestReport, String> {
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (target_hwnd, duration_ms);
        Err("Window streaming self-test is Windows-only".into())
    }
    #[cfg(target_os = "windows")]
    {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("create self-test runtime: {e}"))?;

        rt.block_on(async move {
            let mut own_test_src = None;
            let hwnd_id = if let Some(h) = target_hwnd {
                h
            } else {
                let (h, handle) = spawn_self_test_source_window()?;
                own_test_src = Some((h, handle));
                h
            };

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .map_err(|e| format!("bind loopback tcp: {e}"))?;
            let addr = listener
                .local_addr()
                .map_err(|e| format!("local_addr: {e}"))?;

            let stream_id = 77_001u64;
            let mut key = [0u8; 32];
            getrandom::fill(&mut key).map_err(|e| format!("getrandom key: {e}"))?;

            let (tx_sock, rx_sock) = tokio::join!(TcpStream::connect(addr), listener.accept(),);
            let tx_sock = tx_sock.map_err(|e| format!("connect loopback: {e}"))?;
            let (rx_sock, _) = rx_sock.map_err(|e| format!("accept loopback: {e}"))?;

            let (request_tx, request_rx) = flume::unbounded();
            let (ended_tx, ended_rx) = flume::unbounded();
            let mut receiver = WindowStreamReceiverHandle::start(
                stream_id,
                WindowId(hwnd_id),
                false,
                StreamSpawnMode::NormalWindow,
                "Self-Test Window".into(),
                "yestkvm".into(),
                640,
                380,
                6_000,
                key,
                rx_sock,
                Some(request_tx),
                None,
            )?;

            let mut sender = WindowStreamSenderHandle::start(
                stream_id,
                StreamTarget::Window(WindowId(hwnd_id)),
                "Self-Test Window".into(),
                "yestkvm".into(),
                640,
                380,
                StreamQualityPreset::Balanced,
                Arc::default(),
                key,
                tx_sock,
                Some(ended_tx),
            )?;

            let end_at = Instant::now() + Duration::from_millis(duration_ms.max(800));
            while Instant::now() < end_at {
                while request_rx.try_recv().is_ok() {
                    sender.request_keyframe();
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }

            let tx_stats = sender.stats();
            let rx_stats = receiver.stats();
            sender.stop();
            receiver.stop();
            if let Some((h, handle)) = own_test_src {
                close_hwnd(h);
                let _ = handle.join();
            }

            let caps = crate::probe_local_stream_capabilities();
            let report = SelfTestReport {
                encoder_name: caps.encoder_name,
                hw_encoder: tx_stats.codec_name.contains("HW"),
                width: tx_stats.width,
                height: tx_stats.height,
                frames_encoded: tx_stats.frames_processed,
                frames_decoded: rx_stats.frames_processed,
                avg_fps: ((rx_stats.frames_processed * 1000) / duration_ms.max(800)) as u16,
                duration_ms: duration_ms.max(800),
            };
            if report.frames_encoded == 0
                && let Ok((_, reason)) = ended_rx.try_recv()
            {
                return Err(reason);
            }
            if report.frames_decoded == 0 {
                return Err(format!(
                    "loopback produced {} encoded frames but 0 decoded frames",
                    report.frames_encoded
                ));
            }
            Ok(report)
        })
    }
}

/// Runs an end-to-end local `WGC CreateForMonitor` -> MF H.264 -> encrypted TCP loopback ->
/// MF Decode -> DXGI SwapChain self-test on Windows.
pub fn run_display_loopback_self_test(
    monitor_id: Option<String>,
    duration_ms: u64,
) -> Result<SelfTestReport, String> {
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (monitor_id, duration_ms);
        Err("Display streaming self-test is Windows-only".into())
    }
    #[cfg(target_os = "windows")]
    {
        let outputs: Vec<DisplayOutputInfo> = win_probe_display_outputs();
        let chosen = if let Some(req_id) = monitor_id.as_deref() {
            outputs
                .iter()
                .find(|o| o.monitor_id.eq_ignore_ascii_case(req_id))
                .cloned()
        } else {
            outputs
                .iter()
                .find(|o| o.is_virtual)
                .or_else(|| outputs.iter().find(|o| !o.is_primary))
                .or_else(|| outputs.first())
                .cloned()
        }
        .ok_or_else(|| "no active Windows display outputs found".to_string())?;

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("create display self-test runtime: {e}"))?;

        rt.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .map_err(|e| format!("bind loopback tcp: {e}"))?;
            let addr = listener
                .local_addr()
                .map_err(|e| format!("local_addr: {e}"))?;

            let stream_id = 77_002u64;
            let mut key = [0u8; 32];
            getrandom::fill(&mut key).map_err(|e| format!("getrandom key: {e}"))?;

            let (tx_sock, rx_sock) = tokio::join!(TcpStream::connect(addr), listener.accept());
            let tx_sock = tx_sock.map_err(|e| format!("connect loopback: {e}"))?;
            let (rx_sock, _) = rx_sock.map_err(|e| format!("accept loopback: {e}"))?;

            let (request_tx, request_rx) = flume::unbounded();
            let (ended_tx, ended_rx) = flume::unbounded();
            let target = StreamTarget::Display {
                monitor_id: chosen.monitor_id.clone(),
                rect_x: chosen.x,
                rect_y: chosen.y,
                rect_w: chosen.width,
                rect_h: chosen.height,
            };
            let (mut anim_hwnd, mut anim_handle) = (0u64, None);
            if let Ok((h, handle)) = spawn_self_test_source_window() {
                anim_hwnd = h;
                anim_handle = Some(handle);
            }
            let src_w = chosen.width.max(64) as u32;
            let src_h = chosen.height.max(64) as u32;
            let mut receiver = WindowStreamReceiverHandle::start(
                stream_id,
                WindowId(0),
                true,
                StreamSpawnMode::NormalWindow,
                format!("Display {}", chosen.monitor_id),
                chosen.adapter_name.clone(),
                src_w,
                src_h,
                StreamQualityPreset::Balanced.bitrate_kbps(),
                key,
                rx_sock,
                Some(request_tx),
                None,
            )?;

            let mut sender = WindowStreamSenderHandle::start(
                stream_id,
                target,
                format!("Display {}", chosen.monitor_id),
                chosen.adapter_name,
                src_w,
                src_h,
                StreamQualityPreset::Balanced,
                Arc::default(),
                key,
                tx_sock,
                Some(ended_tx),
            )?;

            let end_at = Instant::now() + Duration::from_millis(duration_ms.max(800));
            while Instant::now() < end_at {
                while request_rx.try_recv().is_ok() {
                    sender.request_keyframe();
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }

            let tx_stats = sender.stats();
            let rx_stats = receiver.stats();
            sender.stop();
            receiver.stop();
            if anim_hwnd != 0 {
                close_hwnd(anim_hwnd);
            }
            if let Some(h) = anim_handle.take() {
                let _ = h.join();
            }

            let caps = crate::probe_local_stream_capabilities();
            let report = SelfTestReport {
                encoder_name: caps.encoder_name,
                hw_encoder: tx_stats.codec_name.contains("HW"),
                width: tx_stats.width,
                height: tx_stats.height,
                frames_encoded: tx_stats.frames_processed,
                frames_decoded: rx_stats.frames_processed,
                avg_fps: ((rx_stats.frames_processed * 1000) / duration_ms.max(800)) as u16,
                duration_ms: duration_ms.max(800),
            };
            if report.frames_encoded == 0
                && let Ok((_, reason)) = ended_rx.try_recv()
            {
                return Err(reason);
            }
            if report.frames_decoded == 0 {
                return Err(format!(
                    "display loopback produced {} encoded frames but 0 decoded frames",
                    report.frames_encoded
                ));
            }
            Ok(report)
        })
    }
}

#[cfg(all(test, target_os = "windows"))]
mod live_quality_tests {
    use super::*;

    async fn connected() -> (TcpStream, TcpStream) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (tx, rx) = tokio::join!(
            TcpStream::connect(listener.local_addr().unwrap()),
            listener.accept()
        );
        (tx.unwrap(), rx.unwrap().0)
    }

    fn viewer(
        size: (u32, u32),
        socket: TcpStream,
        requests: flume::Sender<ViewerRequest>,
    ) -> WindowStreamReceiverHandle {
        WindowStreamReceiverHandle::start(
            5,
            WindowId(1),
            false,
            StreamSpawnMode::NormalWindow,
            "Codec test".into(),
            "test".into(),
            size.0,
            size.1,
            8_000,
            [9; 32],
            socket,
            Some(requests),
            None,
        )
        .unwrap()
    }

    async fn first_picture(receiver: &WindowStreamReceiverHandle) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while receiver.stats().frames_processed < 10 {
            assert!(Instant::now() < deadline, "no picture");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Counts the pictures shown in `time`, and the longest time without a new one.
    async fn watch(receiver: &WindowStreamReceiverHandle, time: Duration) -> (u64, Duration) {
        let start = Instant::now();
        let first = receiver.stats().frames_processed;
        let (mut last, mut since, mut gap) = (first, start, Duration::ZERO);
        while start.elapsed() < time {
            tokio::time::sleep(Duration::from_millis(5)).await;
            let shown = receiver.stats().frames_processed;
            if shown != last {
                (last, since) = (shown, Instant::now());
            }
            gap = gap.max(since.elapsed());
        }
        (last - first, gap)
    }

    /// Needs graphics cards that encode and decode HEVC.
    #[test]
    #[ignore = "opens windows and uses the real encoder"]
    fn a_running_stream_changes_its_codec() {
        assert!(crate::decodes_hevc(), "no HEVC on this PC");
        // The daemon looks for the encoders when it starts.
        crate::probe_local_stream_capabilities();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let (hwnd, source) = spawn_self_test_source_window().unwrap();
            let (tx, rx) = connected().await;
            let (request_tx, request_rx) = flume::unbounded();
            let mut receiver = viewer((640, 380), rx, request_tx);
            let hevc = Arc::new(AtomicBool::new(false));
            let mut sender = WindowStreamSenderHandle::start(
                5,
                StreamTarget::Window(WindowId(hwnd)),
                "Codec test".into(),
                "test".into(),
                640,
                380,
                StreamQualityPreset::Balanced,
                Arc::clone(&hevc),
                [9; 32],
                tx,
                None,
            )
            .unwrap();
            first_picture(&receiver).await;
            for on in [false, true, false, true] {
                hevc.store(on, Ordering::Release);
                let (pictures, gap) = watch(&receiver, Duration::from_millis(1500)).await;
                let (sent, got) = (sender.stats().codec_name, receiver.stats().codec_name);
                eprintln!("{sent}, {got}: {pictures} pictures, longest gap {gap:?}");
                let codec = if on { "HEVC" } else { "H.264" };
                assert!(sent.starts_with(codec) && got.starts_with(codec));
                assert!(gap < Duration::from_millis(200), "the picture froze");
            }
            assert_eq!(request_rx.drain().count(), 0, "nothing broke");
            sender.stop();
            receiver.stop();
            close_hwnd(hwnd);
            let _ = source.join();
        });
    }

    #[test]
    #[ignore = "opens a window, needs a graphics card"]
    fn a_viewer_without_working_hevc_asks_for_h264() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let (mut tx, rx) = connected().await;
            let (request_tx, request_rx) = flume::unbounded();
            let mut receiver = viewer((640, 380), rx, request_tx);
            let cipher = VideoFrameCipher::new(&[9; 32], 5, 1);
            for seq in 1..=60 {
                let frame = EncodedVideoFrame {
                    seq,
                    pts_us: seq * 50_000,
                    width: 640,
                    height: 380,
                    flags: FRAME_FLAG_KEYFRAME,
                    codec: StreamCodec::HevcAnnexB,
                    payload: vec![0, 0, 0, 1, 0x26, 1, 0xAF, 7, 7, 7],
                    changed: Vec::new(),
                };
                crate::write_encrypted_video_frame(&mut tx, &cipher, &frame)
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            receiver.stop();
            crate::win_codec::hevc_works_again();
            let asked = request_rx.drain().filter(|r| *r == ViewerRequest::NoHevc);
            assert_eq!(asked.count(), 1);
        });
    }

    /// Needs a desktop and a GPU: `cargo test -p kvm-stream -- --ignored live_quality`.
    #[test]
    #[ignore = "opens a window and uses the real encoder"]
    fn live_quality_change_keeps_the_stream_running() {
        crate::probe_local_stream_capabilities();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (hwnd, source) = spawn_self_test_source_window().unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (tx, rx) = tokio::join!(TcpStream::connect(addr), listener.accept());
            let (mut rx, _) = rx.unwrap();
            tokio::spawn(async move {
                let mut sink = tokio::io::sink();
                let _ = tokio::io::copy(&mut rx, &mut sink).await;
            });

            let low = StreamQualityPreset::from_str_lossy("custom 360p 30fps 2mbps");
            let sender = WindowStreamSenderHandle::start(
                1,
                StreamTarget::Window(WindowId(hwnd)),
                "test".into(),
                "test".into(),
                1280,
                720,
                low,
                Arc::default(),
                [7; 32],
                tx.unwrap(),
                None,
            )
            .unwrap();
            while sender.stats().frames_processed < 10 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            // Past the change to the exact size of the window.
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let before = sender.stats();
            assert!(before.height <= 360, "{}x{}", before.width, before.height);
            assert_eq!(before.bitrate_kbps, 2_000);

            sender.set_quality(StreamQualityPreset::from_str_lossy(
                "custom native 60fps 30mbps",
            ));
            // The picture goes on at the old size until the encoder for the new one is ready.
            let asked = Instant::now();
            let (mut sent, mut since, mut gap) = (0, asked, Duration::ZERO);
            let mut grown = None;
            while asked.elapsed() < Duration::from_secs(3) {
                tokio::time::sleep(Duration::from_millis(5)).await;
                let now = sender.stats();
                if now.frames_processed != sent {
                    (sent, since) = (now.frames_processed, Instant::now());
                }
                gap = gap.max(since.elapsed());
                if now.height > before.height {
                    grown.get_or_insert(asked.elapsed());
                }
            }
            let after = sender.stats();
            drop(sender);
            close_hwnd(hwnd);
            drop(source);

            eprintln!("new size after {grown:?}, longest gap {gap:?}");
            assert!(grown.is_some(), "still {}x{}", after.width, after.height);
            assert_eq!(after.bitrate_kbps, 30_000);
            assert!(gap < Duration::from_millis(200), "the picture froze");
        });
    }

    /// Windows captures blank frames while it animates a maximize. They must not reach the viewer.
    #[test]
    #[ignore = "opens a window; run alone: cargo test -p kvm-stream -- --ignored maximizing_never"]
    fn maximizing_never_shows_a_blank_picture() {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{SW_MAXIMIZE, ShowWindow};

        let (hwnd, _source) = spawn_self_test_source_window().unwrap();
        let mut cap = crate::win_capture::WgcWindowCapture::open(hwnd).unwrap();
        let start = Instant::now();
        let mut maximized = false;
        let (mut frames, mut blank) = (Vec::new(), 0);
        while start.elapsed() < Duration::from_millis(1800) {
            if !maximized && start.elapsed() > Duration::from_millis(600) {
                maximized = true;
                // SAFETY: Maximizes the test's own window.
                unsafe {
                    let _ = ShowWindow(HWND(hwnd as *mut std::ffi::c_void), SW_MAXIMIZE);
                }
            }
            if let Some((tex, w, h)) = cap
                .wait_and_acquire_frame(Duration::from_millis(16))
                .unwrap()
            {
                let row = cap.read_bgra_region(&tex, (0, h / 2, w, 1)).unwrap();
                blank += usize::from(row.iter().all(|b| *b == 0));
                frames.push((w, h));
            }
        }
        close_hwnd(hwnd);
        assert_eq!(blank, 0, "of {} frames", frames.len());
        assert!(frames.last().unwrap().0 > frames[0].0, "never grew");
    }

    /// The window as it is now: drains frames the capture pool held on to.
    fn current_pixels(
        cap: &mut crate::win_capture::WgcWindowCapture,
        tries: u32,
    ) -> (Vec<u8>, u32, u32) {
        let mut latest = None;
        for _ in 0..tries {
            if let Some(frame) = cap
                .wait_and_acquire_frame(Duration::from_millis(50))
                .unwrap()
            {
                latest = Some(frame);
            }
        }
        let (tex, w, h) = latest.expect("no frame of the source window");
        (cap.read_bgra_region(&tex, (0, 0, w, h)).unwrap(), w, h)
    }

    /// Still text has to reach the viewer pixel for pixel while other parts keep moving.
    /// Needs a desktop and a GPU. Run it in release, since a debug build compares tiles too slowly
    /// for this window, which repaints all of itself every frame:
    /// `cargo test --release -p kvm-stream -- --ignored still_text`.
    #[test]
    #[ignore = "opens windows and uses the real encoder"]
    fn still_text_reaches_the_viewer_pixel_for_pixel() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (hwnd, source) = spawn_self_test_source_window().unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (tx, rx) = tokio::join!(TcpStream::connect(addr), listener.accept());
            let (rx, _) = rx.unwrap();
            let key = [9; 32];
            let mut source_cap = crate::win_capture::WgcWindowCapture::open(hwnd).unwrap();
            let mut first = None;
            while first.is_none() {
                first = source_cap
                    .wait_and_acquire_frame(Duration::from_millis(50))
                    .unwrap();
            }
            // The video is the window rounded down to even sizes.
            let (_, cap_w, cap_h) = first.unwrap();
            let (cap_w, cap_h) = (cap_w & !1, cap_h & !1);
            let mut receiver = WindowStreamReceiverHandle::start(
                5,
                WindowId(hwnd),
                false,
                StreamSpawnMode::NormalWindow,
                "Still text".into(),
                "test".into(),
                cap_w,
                cap_h,
                20_000,
                key,
                rx,
                None,
                None,
            )
            .unwrap();
            let mut sender = WindowStreamSenderHandle::start(
                5,
                StreamTarget::Window(WindowId(hwnd)),
                "Still text".into(),
                "test".into(),
                cap_w,
                cap_h,
                StreamQualityPreset::from_str_lossy("custom native 60fps 20mbps"),
                Arc::default(),
                key,
                tx.unwrap(),
                None,
            )
            .unwrap();
            tokio::time::sleep(Duration::from_millis(3000)).await;

            // Tiles that look the same in two captures of the window, taken before and after
            // reading the viewer, did not change in between; the bar may have moved through others.
            let before = current_pixels(&mut source_cap, 20);
            let shown = receiver.exact.composed();
            let after = current_pixels(&mut source_cap, 6);
            sender.stop();
            receiver.stop();
            close_hwnd(hwnd);
            drop(source);

            let (w, h, exact, picture) = shown.expect("viewer did not show the video 1:1");
            let ((before, bw, bh), (after, _, _)) = (before, after);
            assert!(bw >= w && bh >= h, "{bw}x{bh} vs {w}x{h}");
            let window = (0, 0, bw, bh);
            let viewer = (0, 0, w, h);
            let bgr = |px: Vec<u8>| -> Vec<u8> {
                px.chunks(4).flat_map(|p| [p[0], p[1], p[2]]).collect()
            };

            let grid = crate::refine::TileGrid::new(w, h);
            let mut text_tiles = 0;
            let mut compared = 0;
            for index in 0..grid.count() as u32 {
                let rect = grid.rect(index);
                let then = crate::refine::tile_pixels(&before, window, rect).unwrap();
                let now = crate::refine::tile_pixels(&after, window, rect).unwrap();
                if then != now {
                    continue;
                }
                let colors: std::collections::HashSet<_> =
                    then.chunks(4).map(|p| [p[0], p[1], p[2]]).collect();
                let is_text = colors.len() >= 20;
                if is_text {
                    text_tiles += 1;
                    assert!(
                        exact.contains(&rect),
                        "still text in {rect:?} was not sent exactly"
                    );
                }
                if exact.contains(&rect) {
                    compared += 1;
                    let shown = crate::refine::tile_pixels(&picture, viewer, rect).unwrap();
                    assert!(
                        bgr(shown) == bgr(then),
                        "tile {rect:?} differs from the window"
                    );
                }
            }
            assert!(text_tiles >= 3, "only {text_tiles} still tiles with text");
            eprintln!(
                "{w}x{h}: {} of {} tiles exact, {compared} compared, {text_tiles} with text",
                exact.len(),
                grid.count()
            );
        });
    }
}
