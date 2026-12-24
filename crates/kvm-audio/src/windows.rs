use crate::{CHANNELS, CaptureEvent, FRAME_BYTES, JitterBuffer, SAMPLE_RATE};
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{
    BLOB, CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::Win32::System::Threading::{CreateEventW, GetCurrentProcessId, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{HRESULT, IUnknown, Interface, Ref, Result, implement};

/// 10 ms of sound, the size of one message.
const PACKET: usize = SAMPLE_RATE as usize / 100 * FRAME_BYTES;
/// Silence is sent on for this many packets, then not at all until something plays again.
const SILENT_TAIL: u32 = 30;
/// Windows adds noise of 1 when it converts to 16 bits, so silence is never all zeros.
const NOISE: u16 = 2;
const DEVICE_BUFFER_100NS: i64 = 200_000;
const RETRY: Duration = Duration::from_secs(1);

fn format() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: CHANNELS as u16,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: SAMPLE_RATE * FRAME_BYTES as u32,
        nBlockAlign: FRAME_BYTES as u16,
        wBitsPerSample: 16,
        cbSize: 0,
    }
}

struct Com(bool);

impl Com {
    fn new() -> Self {
        Self(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

struct Event(HANDLE);

impl Event {
    fn new() -> Result<Self> {
        Ok(Self(unsafe { CreateEventW(None, false, false, None)? }))
    }

    fn wait(&self) -> bool {
        unsafe { WaitForSingleObject(self.0, 200) == WAIT_OBJECT_0 }
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Records everything this PC plays except Yest KVM itself, so sound from the other PC is
/// never sent back to it.
pub struct SoundCapture {
    stop: Arc<AtomicBool>,
}

impl SoundCapture {
    /// `on_event` runs on the recording thread.
    pub fn start(mut on_event: impl FnMut(CaptureEvent<'_>) + Send + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        std::thread::spawn(move || {
            let _com = Com::new();
            if let Err(e) = capture(&stopped, &mut on_event) {
                on_event(CaptureEvent::Failed(e.message()));
            }
        });
        Self { stop }
    }
}

impl Drop for SoundCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(flume::Sender<()>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(&self, _: Ref<IActivateAudioInterfaceAsyncOperation>) -> Result<()> {
        let _ = self.0.send(());
        Ok(())
    }
}

/// An audio client for the sound of all processes except our own (Windows 10 2004 and later).
fn open_loopback() -> Result<IAudioClient> {
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: unsafe { GetCurrentProcessId() },
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    // Dropping a variant frees its blob, but this one points at `params` on the stack.
    let variant = ManuallyDrop::new(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                Anonymous: PROPVARIANT_0_0_0 {
                    blob: BLOB {
                        cbSize: size_of_val(&params) as u32,
                        pBlobData: (&raw mut params).cast(),
                    },
                },
                ..Default::default()
            }),
        },
    });
    let (done_tx, done_rx) = flume::bounded(1);
    let handler: IActivateAudioInterfaceCompletionHandler = Activated(done_tx).into();
    unsafe {
        let operation = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*variant),
            &handler,
        )?;
        // Windows reads the parameters until the call completes, so they must stay here.
        let _ = done_rx.recv();
        let mut result = HRESULT(0);
        let mut client: Option<IUnknown> = None;
        operation.GetActivateResult(&mut result, &mut client)?;
        result.ok()?;
        client
            .ok_or_else(windows::core::Error::empty)?
            .cast::<IAudioClient>()
    }
}

fn peak(pcm: &[u8]) -> u16 {
    pcm.as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b).unsigned_abs())
        .max()
        .unwrap_or(0)
}

fn capture(stop: &AtomicBool, on_event: &mut impl FnMut(CaptureEvent<'_>)) -> Result<()> {
    let client = open_loopback()?;
    let event = Event::new()?;
    let format = format();
    let source: IAudioCaptureClient = unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
            DEVICE_BUFFER_100NS,
            0,
            &format,
            None,
        )?;
        client.SetEventHandle(event.0)?;
        client.GetService()?
    };
    unsafe { client.Start()? };
    let mut pending: Vec<u8> = Vec::with_capacity(PACKET * 4);
    let mut silent = SILENT_TAIL;
    while !stop.load(Ordering::Relaxed) {
        if !event.wait() {
            continue;
        }
        while unsafe { source.GetNextPacketSize()? } > 0 {
            let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0, 0);
            unsafe {
                source.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                let bytes = frames as usize * FRAME_BYTES;
                if data.is_null() || flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                    pending.resize(pending.len() + bytes, 0);
                } else {
                    pending.extend_from_slice(std::slice::from_raw_parts(data, bytes));
                }
                source.ReleaseBuffer(frames)?;
            }
        }
        let whole = pending.len() / PACKET * PACKET;
        for packet in pending[..whole].as_chunks::<PACKET>().0 {
            silent = if peak(packet) <= NOISE {
                silent.saturating_add(1)
            } else {
                0
            };
            if silent <= SILENT_TAIL {
                on_event(CaptureEvent::Pcm(packet));
            }
        }
        pending.drain(..whole);
    }
    let _ = unsafe { client.Stop() };
    Ok(())
}

/// Plays the other PC's sound on the default output, and moves along when that changes.
pub struct SoundPlayer {
    stop: Arc<AtomicBool>,
    buffer: Arc<Mutex<JitterBuffer>>,
}

impl SoundPlayer {
    pub fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let buffer = Arc::new(Mutex::new(JitterBuffer::default()));
        let (stopped, queue) = (stop.clone(), buffer.clone());
        std::thread::spawn(move || {
            let _com = Com::new();
            while !stopped.load(Ordering::Relaxed) {
                if let Err(e) = play(&stopped, &queue) {
                    // Also the normal case while no speakers are connected.
                    tracing::debug!("sound output: {e}");
                    std::thread::sleep(RETRY);
                }
            }
        });
        Self { stop, buffer }
    }

    pub fn push(&self, pcm: &[u8]) {
        self.buffer.lock().unwrap().push(pcm);
    }
}

impl Drop for SoundPlayer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn default_output(devices: &IMMDeviceEnumerator) -> Result<(IMMDevice, String)> {
    unsafe {
        let device = devices.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let id = device.GetId()?;
        let name = id.to_string().unwrap_or_default();
        CoTaskMemFree(Some(id.0 as _));
        Ok((device, name))
    }
}

/// Returns when asked to stop or when another output became the default.
fn play(stop: &AtomicBool, buffer: &Mutex<JitterBuffer>) -> Result<()> {
    let devices: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
    let (device, id) = default_output(&devices)?;
    let event = Event::new()?;
    let format = format();
    let (client, sink, size) = unsafe {
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            DEVICE_BUFFER_100NS,
            0,
            &format,
            None,
        )?;
        client.SetEventHandle(event.0)?;
        let sink: IAudioRenderClient = client.GetService()?;
        let size = client.GetBufferSize()?;
        client.Start()?;
        (client, sink, size)
    };
    let mut checked = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        event.wait();
        unsafe {
            let free = size.saturating_sub(client.GetCurrentPadding()?);
            if free > 0 {
                let data = sink.GetBuffer(free)?;
                let out = std::slice::from_raw_parts_mut(data.cast::<[i16; 2]>(), free as usize);
                buffer.lock().unwrap().fill(out);
                sink.ReleaseBuffer(free, 0)?;
            }
        }
        if checked.elapsed() >= RETRY {
            checked = Instant::now();
            if default_output(&devices)?.1 != id {
                break;
            }
        }
    }
    let _ = unsafe { client.Stop() };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records for `time` and returns the packets that were not silent.
    fn record(time: Duration) -> Vec<Vec<u8>> {
        let (tx, rx) = flume::unbounded();
        let capture = SoundCapture::start(move |event| {
            let _ = tx.send(match event {
                CaptureEvent::Pcm(pcm) => Ok(pcm.to_vec()),
                CaptureEvent::Failed(message) => Err(message),
            });
        });
        std::thread::sleep(time);
        drop(capture);
        rx.drain()
            .map(|packet| packet.expect("recording"))
            .filter(|packet| peak(packet) > NOISE)
            .collect()
    }

    /// Plays a tone too quiet to hear. Close other programs that play sound first.
    #[test]
    #[ignore = "needs a Windows session with speakers and no other sound"]
    fn our_own_playback_is_not_recorded() {
        let player = SoundPlayer::start();
        let playing = Arc::new(AtomicBool::new(true));
        let feeding = playing.clone();
        let feeder = std::thread::spawn(move || {
            while feeding.load(Ordering::Relaxed) {
                player.push(&[8, 0, 8, 0].repeat(PACKET / FRAME_BYTES));
                std::thread::sleep(Duration::from_millis(10));
            }
            player.buffer.lock().unwrap().queued_ms()
        });
        let heard = record(Duration::from_secs(2));
        playing.store(false, Ordering::Relaxed);
        let queued = feeder.join().unwrap();
        assert!(queued < 120, "nothing plays: {queued} ms queued");
        assert_eq!(heard.len(), 0);
    }

    /// Run while another program plays sound.
    #[test]
    #[ignore = "needs another program that plays sound"]
    fn other_programs_are_recorded() {
        let heard = record(Duration::from_secs(2));
        assert!(heard.len() > 100);
    }
}
