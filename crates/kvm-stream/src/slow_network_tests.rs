//! How a stream behaves on a network that is slower than its bitrate. Uses the real capture and
//! encoder, and a reader that takes the bytes only as fast as the pretended network.
//!
//! `cargo test --release -p kvm-stream -- --ignored --nocapture slow_network`

use crate::win_viewer::close_hwnd;
use crate::{
    EncodedVideoFrame, FRAME_FLAG_KEYFRAME, StreamCodec, StreamQualityPreset, StreamTarget,
    VideoCodec, VideoFrameCipher, WindowId, WindowStreamSenderHandle, read_encrypted_video_frame,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, DIB_RGB_COLORS, EndPaint, InvalidateRect,
    PAINTSTRUCT, SRCCOPY, StretchDIBits,
};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE,
    ProcessPowerThrottling, SetProcessInformation,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW,
    HWND_BOTTOM, MSG, PostQuitMessage, RegisterClassW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SetTimer, SetWindowPos, ShowWindow, WM_CLOSE, WM_DESTROY, WM_PAINT,
    WM_TIMER, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::w;

const NOISE_W: usize = 320;
const NOISE_H: usize = 180;

/// Moving noise, about as hard to compress as a video.
static NOISE: Mutex<(u64, Vec<u32>)> = Mutex::new((1, Vec::new()));
static MOVING: AtomicBool = AtomicBool::new(true);

unsafe extern "system" fn busy_proc(
    window: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TIMER => {
            if MOVING.load(Ordering::Acquire) {
                // SAFETY: Repaints the test's own window.
                unsafe {
                    let _ = InvalidateRect(Some(window), None, false);
                }
            }
            LRESULT(0)
        }
        WM_PAINT => {
            let mut guard = NOISE.lock().unwrap();
            let (seed, pixels) = &mut *guard;
            let mut random = || {
                *seed ^= *seed << 13;
                *seed ^= *seed >> 7;
                *seed ^= *seed << 17;
                *seed
            };
            // Grey in 64 shades. Full colors can't be squeezed below what a slow network takes.
            let mut shade = |_| 0x01_01_01 * (96 + (random() >> 32) as u32 % 64);
            if pixels.is_empty() {
                pixels.extend((0..NOISE_W * NOISE_H).map(&mut shade));
            }
            // Everything moves, and a part of it is new.
            pixels.rotate_left(NOISE_W + 1);
            let from = shade(0) as usize % (NOISE_H - 24) * NOISE_W;
            for px in &mut pixels[from..from + 24 * NOISE_W] {
                *px = shade(0);
            }
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: NOISE_W as i32,
                    biHeight: -(NOISE_H as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            // SAFETY: Paints the test's own window from a buffer of the size in `info`.
            unsafe {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(window, &raw mut ps);
                let mut client = RECT::default();
                let _ = GetClientRect(window, &raw mut client);
                StretchDIBits(
                    dc,
                    0,
                    0,
                    client.right,
                    client.bottom,
                    0,
                    0,
                    NOISE_W as i32,
                    NOISE_H as i32,
                    Some(pixels.as_ptr().cast()),
                    &raw const info,
                    DIB_RGB_COLORS,
                    SRCCOPY,
                );
                let _ = EndPaint(window, &raw const ps);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            // SAFETY: Closes the test's own window.
            unsafe {
                let _ = DestroyWindow(window);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: Ends this thread's message loop.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: Default handling for everything else.
        _ => unsafe { DefWindowProcW(window, msg, wparam, lparam) },
    }
}

/// Opens a window full of moving noise below all others, without taking the focus.
pub(crate) fn spawn_busy_window(width: i32, height: i32) -> (u64, std::thread::JoinHandle<()>) {
    let (tx, rx) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        // SAFETY: Creates and runs a window on this thread.
        unsafe {
            let instance = GetModuleHandleW(None).unwrap();
            let class = w!("YestKvmBusyTestWindow");
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(busy_proc),
                hInstance: instance.into(),
                lpszClassName: class,
                ..Default::default()
            });
            let window = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                class,
                w!("Yest KVM stream test"),
                WS_POPUP,
                0,
                0,
                width,
                height,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .unwrap();
            let _ = SetWindowPos(
                window,
                Some(HWND_BOTTOM),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
            let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
            SetTimer(Some(window), 1, 15, None);
            tx.send(window.0 as u64).unwrap();
            let mut msg = MSG::default();
            while GetMessageW(&raw mut msg, None, 0, 0).0 > 0 {
                DispatchMessageW(&raw const msg);
            }
        }
    });
    (rx.recv().unwrap(), thread)
}

struct Got {
    at: Instant,
    bytes: usize,
    frame: EncodedVideoFrame,
}

/// Passes on what `from` receives at `bits` per second. 0 means no limit.
async fn relay_slowly(mut from: TcpStream, mut to: tokio::io::DuplexStream, bits: Arc<AtomicU64>) {
    let mut buf = [0u8; 2048];
    let (mut limit, mut since, mut passed) = (0, Instant::now(), 0u64);
    loop {
        let Ok(n @ 1..) = from.read(&mut buf).await else {
            return;
        };
        let now_limit = bits.load(Ordering::Acquire);
        if now_limit != limit {
            (limit, since, passed) = (now_limit, Instant::now(), 0);
        }
        passed += n as u64;
        if let Some(micros) = (passed * 8 * 1_000_000).checked_div(limit) {
            let due = since + Duration::from_micros(micros);
            let now = Instant::now();
            if due > now + Duration::from_millis(1) {
                tokio::time::sleep(due - now).await;
            } else if now > due + Duration::from_millis(20) {
                // Nothing was sent for a while. That time can't be used later.
                (since, passed) = (now, 0);
            }
        }
        if to.write_all(&buf[..n]).await.is_err() {
            return;
        }
    }
}

#[derive(Debug)]
pub(crate) struct Phase {
    /// The bitrate at the end.
    pub kbps: u32,
    pub fps: f64,
    pub mbps: f64,
    pub delay_ms: [u64; 3],
    pub longest_gap_ms: u64,
    /// When that gap began, and how far apart its frames were captured. A short time there means
    /// the frame waited in the encoder or the network, not in the window or the capture.
    #[allow(dead_code)]
    pub gap_began_captured_ms: (u64, Option<u64>),
    pub keyframes: usize,
    /// Percent of the bytes that went to whole pictures.
    #[allow(dead_code)]
    pub keyframe_share: f64,
}

fn phase(got: &[Got], kbps: u32, from: Instant, to: Instant, zero: Instant) -> Phase {
    let all: Vec<_> = got.iter().filter(|g| g.at >= from && g.at < to).collect();
    let video: Vec<_> = all
        .iter()
        .filter(|g| g.frame.codec != StreamCodec::LosslessTiles)
        .collect();
    let mut delays: Vec<u64> = video
        .iter()
        .map(|g| {
            g.at.saturating_duration_since(zero + Duration::from_micros(g.frame.pts_us))
                .as_millis() as u64
        })
        .collect();
    delays.sort_unstable();
    let pick = |p: usize| {
        delays
            .get(delays.len() * p / 100)
            .or(delays.last())
            .copied()
            .unwrap_or(0)
    };
    let mut times: Vec<_> = video.iter().map(|g| (g.at, Some(g.frame.pts_us))).collect();
    // Until the first frame the encoder opens, which takes longer while the PC is busy.
    if got.iter().any(|g| g.at < from) {
        times.insert(0, (from, None));
    }
    times.push((to, None));
    let gap = times.windows(2).max_by_key(|w| w[1].0 - w[0].0).unwrap();
    let bytes: usize = all.iter().map(|g| g.bytes).sum();
    let keys: Vec<_> = video
        .iter()
        .filter(|g| g.frame.flags & FRAME_FLAG_KEYFRAME != 0)
        .collect();
    let secs = (to - from).as_secs_f64();
    Phase {
        kbps,
        fps: (video.len() as f64 / secs * 10.0).round() / 10.0,
        mbps: (bytes as f64 * 8.0 / secs / 1e5).round() / 10.0,
        delay_ms: [pick(50), pick(95), pick(100)],
        longest_gap_ms: (gap[1].0 - gap[0].0).as_millis() as u64,
        gap_began_captured_ms: (
            (gap[0].0 - from).as_millis() as u64,
            gap[0]
                .1
                .zip(gap[1].1)
                .map(|(a, b)| b.saturating_sub(a) / 1_000),
        ),
        keyframes: keys.len(),
        keyframe_share: (keys.iter().map(|g| g.bytes).sum::<usize>() as f64 / bytes.max(1) as f64
            * 100.0)
            .round(),
    }
}

/// Windows 11 gives a program without a visible window longer sleeps than it asks for, which the
/// encoder of AMD feels too. Yest KVM turns that off during a session.
fn keep_short_sleeps() {
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        StateMask: 0,
    };
    // SAFETY: `state` is what this information class takes.
    let _ = unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&raw const state).cast(),
            size_of_val(&state) as u32,
        )
    };
}

/// Streams a busy window for `phases` of `(megabits per second, seconds)`. 0 is no limit, which
/// the first one has to be. The window stands still in phases of less than a second.
pub(crate) fn stream_through(
    codec: VideoCodec,
    quality: &str,
    size: (i32, i32),
    phases: &[(f64, f64)],
) -> Vec<Phase> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    // SAFETY: Paired below. The relay needs short sleeps.
    unsafe { timeBeginPeriod(1) };
    keep_short_sleeps();
    // The daemon looks for the encoders when it starts.
    crate::probe_local_stream_capabilities();
    let result = rt.block_on(async {
        let (window, thread) = spawn_busy_window(size.0, size.1);
        let socket = TcpSocket::new_v4().unwrap();
        // The queue of the pretended network.
        socket.set_recv_buffer_size(32 * 1024).unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(1).unwrap();
        let (tx, rx) = tokio::join!(
            TcpStream::connect(listener.local_addr().unwrap()),
            listener.accept()
        );
        let bits = Arc::new(AtomicU64::new(0));
        let (slow, mut fast) = tokio::io::duplex(8 * 1024 * 1024);
        tokio::spawn(relay_slowly(rx.unwrap().0, slow, Arc::clone(&bits)));
        let got = Arc::new(Mutex::new(Vec::new()));
        let reader = {
            let got = Arc::clone(&got);
            tokio::spawn(async move {
                let cipher = VideoFrameCipher::new(&[3; 32], 1, 1);
                while let Ok(Some(frame)) = read_encrypted_video_frame(&mut fast, &cipher).await {
                    got.lock().unwrap().push(Got {
                        at: Instant::now(),
                        bytes: frame.payload.len(),
                        frame,
                    });
                }
            })
        };
        let mut sender = WindowStreamSenderHandle::start(
            1,
            StreamTarget::Window(WindowId(window)),
            "test".into(),
            "test".into(),
            size.0 as u32,
            size.1 as u32,
            StreamQualityPreset::from_str_lossy(quality),
            Arc::new(AtomicBool::new(codec == VideoCodec::Hevc)),
            [3; 32],
            tx.unwrap(),
            None,
        )
        .unwrap();
        let mut edges = vec![Instant::now()];
        let mut rates = Vec::new();
        for (mbps, secs) in phases {
            bits.store((mbps * 1e6) as u64, Ordering::Release);
            MOVING.store(*secs >= 1.0, Ordering::Release);
            tokio::time::sleep(Duration::from_secs_f64(*secs)).await;
            edges.push(Instant::now());
            rates.push(sender.stats().bitrate_kbps);
        }
        let used = sender.stats().codec_name;
        eprintln!("{used} at {quality}");
        assert!(used.starts_with(codec.name()));
        sender.stop();
        reader.abort();
        close_hwnd(window);
        let _ = thread.join();

        let got = std::mem::take(&mut *got.lock().unwrap());
        // The fastest frame before the network got slow stands for no delay.
        let zero = got
            .iter()
            .filter(|g| g.at < edges[1] && g.frame.codec != StreamCodec::LosslessTiles)
            .map(|g| g.at - Duration::from_micros(g.frame.pts_us))
            .min()
            .expect("no frame arrived");
        eprintln!("first frame after {:?}", got[0].at - edges[0]);
        edges
            .windows(2)
            .zip(rates)
            .map(|(w, kbps)| phase(&got, kbps, w[0], w[1], zero))
            .collect::<Vec<_>>()
    });
    // SAFETY: Paired with the call above.
    unsafe { timeEndPeriod(1) };
    result
}

#[test]
#[ignore = "opens a window and uses the real encoder for half a minute"]
fn slow_network_keeps_the_stream_current() {
    keeps_current(VideoCodec::H264);
}

#[test]
#[ignore = "opens a window and uses the real encoder for half a minute"]
fn slow_network_keeps_an_hevc_stream_current() {
    keeps_current(VideoCodec::Hevc);
}

/// A window that stands still for a moment gets sent again in exact pixels, which is a lot.
#[test]
#[ignore = "opens a window and uses the real encoder"]
fn moving_on_does_not_wait_for_exact_pixels() {
    let limits = [
        (0.0, 3.0),
        (2.0, 4.0),
        (2.0, 0.8),
        (2.0, 3.0),
        (2.0, 0.6),
        (2.0, 3.0),
    ];
    let phases = stream_through(VideoCodec::H264, "balanced", (1280, 720), &limits);
    for (limit, p) in limits.iter().zip(&phases) {
        eprintln!("{limit:?}: {p:?}");
    }
    for p in [&phases[3], &phases[5]] {
        assert!(p.longest_gap_ms < 700, "the video waited: {p:?}");
        assert!(p.fps > 15.0, "frames keep coming: {p:?}");
    }
}

fn keeps_current(codec: VideoCodec) {
    let limits = [(0.0, 3.0), (4.0, 8.0), (1.5, 6.0), (0.0, 8.0)];
    let phases = stream_through(codec, "balanced", (1280, 720), &limits);
    for ((limit, _), p) in limits.iter().zip(&phases) {
        eprintln!("limit {limit:>4} Mbps: {p:?}");
    }
    let [free, slow, slower, free_again] = &phases[..] else {
        panic!("{} phases", phases.len());
    };
    for p in &phases {
        assert!(p.fps > 15.0, "frames keep coming: {p:?}");
        assert!(p.longest_gap_ms < 1_000, "no long freeze: {p:?}");
    }
    assert!(slow.delay_ms[0] < 200, "stays current: {slow:?}");
    assert!(slower.delay_ms[0] < 800, "stays current: {slower:?}");
    // One whole picture on a slow network holds up everything after it.
    assert_eq!(slow.keyframes + slower.keyframes, 0);
    // What the encoder is asked for. It often makes less, so this may be above the limit.
    assert!(slow.kbps < 6_000 && slower.kbps < 3_000);
    assert!(slow.mbps < 4.2 && slower.mbps < 1.7, "what is sent fits");
    assert!(slow.mbps > 2.0, "uses what the network has: {slow:?}");
    assert_eq!((free.kbps, free_again.kbps), (12_000, 12_000));
}
