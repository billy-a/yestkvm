//! Records what this PC plays and plays what the other PC recorded. Sound is always 16-bit
//! little-endian stereo at 48 kHz; Windows converts from and to what the devices use.

mod buffer;
#[cfg(target_os = "windows")]
mod default_devices;
#[cfg(target_os = "windows")]
mod windows;

pub use buffer::JitterBuffer;
#[cfg(target_os = "windows")]
pub use default_devices::DefaultDevices;
#[cfg(target_os = "windows")]
pub use windows::{SoundCapture, SoundPlayer, default_microphone, virtual_microphone};

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
/// Bytes of one sample for both channels.
pub const FRAME_BYTES: usize = CHANNELS * 2;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Source {
    /// Everything this PC plays except Yest KVM itself, so sound from the other PC is never sent
    /// back to it.
    OtherPrograms,
    Microphone,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Output {
    Speakers,
    /// The playing end of a virtual cable. Programs record its other end like a microphone.
    VirtualMicrophone,
}

/// What a [`SoundCapture`] hands to its callback.
pub enum CaptureEvent<'a> {
    Pcm(&'a [u8]),
    /// Recording could not start or stopped for good.
    Failed(String),
}

#[cfg(not(target_os = "windows"))]
pub struct SoundCapture;

#[cfg(not(target_os = "windows"))]
impl SoundCapture {
    pub fn start(_: Source, mut on_event: impl FnMut(CaptureEvent<'_>) + Send + 'static) -> Self {
        on_event(CaptureEvent::Failed("not available on this system".into()));
        Self
    }
}

#[cfg(not(target_os = "windows"))]
pub struct SoundPlayer;

#[cfg(not(target_os = "windows"))]
impl SoundPlayer {
    pub fn start(_: Output) -> Self {
        Self
    }

    pub fn push(&self, _pcm: &[u8]) {}
}

#[cfg(not(target_os = "windows"))]
pub fn default_microphone() -> Option<(String, bool)> {
    None
}

#[cfg(not(target_os = "windows"))]
pub fn virtual_microphone() -> Option<String> {
    None
}
