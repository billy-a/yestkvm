use crate::{CHANNELS, CaptureEvent, FRAME_BYTES, JitterBuffer, Output, SAMPLE_RATE, Source};
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, ERROR_NOT_SUPPORTED, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{
    BLOB, CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM_READ,
};
use windows::Win32::System::Threading::{CreateEventW, GetCurrentProcessId, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{BSTR, Error, HRESULT, IUnknown, Interface, Ref, Result, implement};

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

pub struct Com(bool);

impl Com {
    pub fn new() -> Self {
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

/// Records a [`Source`].
pub struct SoundCapture {
    stop: Arc<AtomicBool>,
}

impl SoundCapture {
    /// `on_event` runs on the recording thread.
    pub fn start(
        source: Source,
        mut on_event: impl FnMut(CaptureEvent<'_>) + Send + 'static,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        std::thread::spawn(move || {
            let _com = Com::new();
            if let Err(e) = capture(source, &stopped, &mut on_event) {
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

fn microphone() -> Result<IMMDevice> {
    unsafe {
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        devices.GetDefaultAudioEndpoint(eCapture, eCommunications)
    }
}

/// Name of the microphone that would be shared, and whether it is only the end of a virtual
/// cable.
pub fn default_microphone() -> Option<(String, bool)> {
    let _com = Com::new();
    let name = device_name(&microphone().ok()?).ok()?;
    let is_virtual = is_cable(&name);
    Some((name, is_virtual))
}

fn open_microphone() -> Result<IAudioClient> {
    let microphone = microphone()?;
    // It has what the other PC sent, which would go straight back.
    if is_cable(&device_name(&microphone)?) {
        return Err(Error::new(
            ERROR_NOT_SUPPORTED.to_hresult(),
            "the default microphone is the virtual one of VB-CABLE",
        ));
    }
    unsafe { microphone.Activate(CLSCTX_ALL, None) }
}

/// Ready to record after `Start`. `event` is set whenever there is something to read.
fn open(source: Source, event: &Event) -> Result<IAudioClient> {
    let (client, kind) = match source {
        Source::OtherPrograms => (open_loopback()?, AUDCLNT_STREAMFLAGS_LOOPBACK),
        Source::Microphone => (open_microphone()?, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY),
    };
    let format = format();
    unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            kind | AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
            DEVICE_BUFFER_100NS,
            0,
            &format,
            None,
        )?;
        client.SetEventHandle(event.0)?;
    }
    Ok(client)
}

fn capture(
    source: Source,
    stop: &AtomicBool,
    on_event: &mut impl FnMut(CaptureEvent<'_>),
) -> Result<()> {
    let event = Event::new()?;
    let client = open(source, &event)?;
    let source: IAudioCaptureClient = unsafe { client.GetService()? };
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

/// Plays sound on an [`Output`], and moves along when Windows gets another default one.
pub struct SoundPlayer {
    stop: Arc<AtomicBool>,
    buffer: Arc<Mutex<JitterBuffer>>,
}

impl SoundPlayer {
    pub fn start(output: Output) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let buffer = Arc::new(Mutex::new(JitterBuffer::default()));
        let (stopped, queue) = (stop.clone(), buffer.clone());
        std::thread::spawn(move || {
            let _com = Com::new();
            while !stopped.load(Ordering::Relaxed) {
                if let Err(e) = play(output, &stopped, &queue) {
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
        let id = device_id(&device)?;
        Ok((device, id))
    }
}

pub fn device_id(device: &IMMDevice) -> Result<String> {
    unsafe {
        let id = device.GetId()?;
        let text = id.to_string().unwrap_or_default();
        CoTaskMemFree(Some(id.0 as _));
        Ok(text)
    }
}

pub fn device_name(device: &IMMDevice) -> Result<String> {
    let name = unsafe {
        device
            .OpenPropertyStore(STGM_READ)?
            .GetValue(&PKEY_Device_FriendlyName)?
    };
    Ok(String::from_utf16_lossy(&BSTR::try_from(&name)?))
}

/// The playing end of VB-CABLE and its name, when it is installed.
fn cable_input(devices: &IMMDeviceEnumerator) -> Result<Option<(IMMDevice, String)>> {
    let mut found = None;
    unsafe {
        let outputs = devices.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        for i in 0..outputs.GetCount()? {
            let device = outputs.Item(i)?;
            let name = device_name(&device)?;
            // There is a second one for 16 channels.
            let stereo = name.starts_with("CABLE Input");
            if is_cable(&name) && (stereo || found.is_none()) {
                found = Some((device, name));
                if stereo {
                    break;
                }
            }
        }
    }
    Ok(found)
}

pub fn is_cable(name: &str) -> bool {
    name.contains("VB-Audio Virtual Cable")
}

/// Name of the virtual microphone cable on this PC, if there is one.
pub fn virtual_microphone() -> Option<String> {
    let _com = Com::new();
    let devices: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ok()?;
    Some(cable_input(&devices).ok()??.1)
}

/// Returns when asked to stop or when another output became the default.
fn play(output: Output, stop: &AtomicBool, buffer: &Mutex<JitterBuffer>) -> Result<()> {
    let devices: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
    let (device, id) = match output {
        Output::Speakers => default_output(&devices)?,
        Output::VirtualMicrophone => {
            cable_input(&devices)?.ok_or_else(windows::core::Error::empty)?
        }
    };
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
            if output == Output::Speakers && default_output(&devices)?.1 != id {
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

    #[test]
    fn only_the_cable_counts_as_a_virtual_microphone() {
        assert!(is_cable("CABLE Input (VB-Audio Virtual Cable)"));
        assert!(!is_cable("Speakers (Realtek(R) Audio)"));
        let _ = virtual_microphone();
    }

    /// Records for `time` and returns the packets that were not silent.
    fn record(time: Duration) -> Vec<Vec<u8>> {
        let (tx, rx) = flume::unbounded();
        let capture = SoundCapture::start(Source::OtherPrograms, move |event| {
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
        let player = SoundPlayer::start(Output::Speakers);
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

    /// Doesn't record anything.
    #[test]
    #[ignore = "needs a microphone"]
    fn the_microphone_can_be_opened() {
        let _com = Com::new();
        let event = Event::new().unwrap();
        let client = open(Source::Microphone, &event).unwrap();
        let _: IAudioCaptureClient = unsafe { client.GetService() }.unwrap();
    }

    /// Run while another program plays sound.
    #[test]
    #[ignore = "needs another program that plays sound"]
    fn other_programs_are_recorded() {
        let heard = record(Duration::from_secs(2));
        assert!(heard.len() > 100);
    }
}
