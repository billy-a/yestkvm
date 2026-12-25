//! Sound, microphone and gamepads between two connected PCs.
//!
//! Sound is asked for by the PC that plays it. The microphone and the gamepads are only ever
//! sent by the PC they are plugged into, after its own user turned that on.

use kvm_audio::{CaptureEvent, Output, SoundCapture, SoundPlayer, Source, virtual_microphone};
use kvm_core::{DeviceDrivers, Options};
use kvm_gamepad::{PadReader, VirtualPads};
use kvm_proto::{ControlMessage, TransportSession};
use std::sync::Arc;

pub struct DeviceLink {
    session: Arc<dyn TransportSession>,
    options: Options,
    /// Told to the other PC last.
    own_drivers: Option<DeviceDrivers>,
    /// `None` until the other PC says something, which older versions never do.
    peer_drivers: Option<DeviceDrivers>,
    /// A driver is being removed, so nothing here may use one.
    drivers_on_hold: bool,
    /// What the user of this PC has to know.
    problems: flume::Sender<String>,
    player: Option<SoundPlayer>,
    capture: Option<SoundCapture>,
    /// Plays the other PC's microphone into the virtual one of this PC.
    mic_player: Option<SoundPlayer>,
    mic_capture: Option<SoundCapture>,
    /// The other PC was told that this one has no virtual microphone.
    mic_refused: bool,
    pads: Option<PadReader>,
    virtual_pads: Option<VirtualPads>,
}

impl DeviceLink {
    pub fn new(session: Arc<dyn TransportSession>, problems: flume::Sender<String>) -> Self {
        Self {
            session,
            options: Options::default(),
            own_drivers: None,
            peer_drivers: None,
            drivers_on_hold: false,
            problems,
            player: None,
            capture: None,
            mic_player: None,
            mic_capture: None,
            mic_refused: false,
            pads: None,
            virtual_pads: None,
        }
    }

    /// Lets go of the drivers while one is removed.
    pub fn hold_drivers(&mut self, hold: bool) {
        self.drivers_on_hold = hold;
        if hold {
            self.tell_drivers(DeviceDrivers::default());
        }
        self.mic_player = None;
        self.virtual_pads = None;
        self.mic_refused = false;
    }

    /// Tells the other PC which drivers this one has, if that changed.
    pub fn set_own_drivers(&mut self, drivers: DeviceDrivers) {
        if !self.drivers_on_hold {
            self.tell_drivers(drivers);
        }
    }

    fn tell_drivers(&mut self, drivers: DeviceDrivers) {
        if self.own_drivers.replace(drivers) != Some(drivers) {
            self.mic_refused = false;
            self.send(ControlMessage::DriverStatus { drivers });
        }
    }

    pub fn peer_drivers(&self) -> Option<DeviceDrivers> {
        self.peer_drivers
    }

    /// Whether to send a device the user shares. Without the driver over there nobody would hear
    /// or see it, so it is not even opened here.
    fn wanted(&self, shared: bool, usable: fn(DeviceDrivers) -> bool) -> bool {
        shared && self.peer_drivers.is_none_or(usable)
    }

    pub fn set_options(&mut self, options: &Options) {
        self.options = *options;
        if options.play_peer_sound != self.player.is_some() {
            let on = options.play_peer_sound;
            self.player = on.then(|| SoundPlayer::start(Output::Speakers));
            self.send(ControlMessage::SoundRequest { on });
        }
        let send_microphone = self.wanted(options.send_microphone, |d| d.microphone);
        if send_microphone != self.mic_capture.is_some() {
            self.mic_capture = send_microphone.then(|| {
                let session = Arc::clone(&self.session);
                let problems = self.problems.clone();
                SoundCapture::start(Source::Microphone, move |event| match event {
                    CaptureEvent::Pcm(pcm) => {
                        let _ = session.send_control(ControlMessage::MicData { pcm: pcm.to_vec() });
                    }
                    CaptureEvent::Failed(err) => {
                        let _ = problems.send(format!("The microphone cannot be used: {err}"));
                    }
                })
            });
            if !send_microphone {
                self.send(ControlMessage::MicStop);
            }
        }
        let send_gamepad = self.wanted(options.send_gamepad, |d| d.gamepad);
        if send_gamepad != self.pads.is_some() {
            self.pads = send_gamepad.then(|| {
                let session = Arc::clone(&self.session);
                PadReader::start(move |(index, state)| {
                    let _ = session.send_control(ControlMessage::GamepadState { index, state });
                })
            });
        }
    }

    /// Gamepads follow the mouse and keyboard: they are sent while those are on the other PC, or
    /// while the user is in a window of the other PC.
    pub fn set_gamepad_active(&self, active: bool) {
        if let Some(pads) = &self.pads {
            pads.set_active(active);
        }
    }

    fn send(&self, message: ControlMessage) {
        let _ = self.session.send_control(message);
    }

    fn tell_user(&self, problem: String) {
        let _ = self.problems.send(problem);
    }

    pub fn handle(&mut self, message: ControlMessage) {
        match message {
            ControlMessage::SoundRequest { on } => {
                self.capture = on.then(|| {
                    let session = Arc::clone(&self.session);
                    SoundCapture::start(Source::OtherPrograms, move |event| {
                        // Sound that does not fit in the send queue is late anyway.
                        let _ = session.send_control(match event {
                            CaptureEvent::Pcm(pcm) => {
                                ControlMessage::SoundData { pcm: pcm.to_vec() }
                            }
                            CaptureEvent::Failed(message) => ControlMessage::SoundError { message },
                        });
                    })
                });
            }
            ControlMessage::SoundData { pcm } => {
                if let Some(player) = &self.player {
                    player.push(&pcm);
                }
            }
            ControlMessage::SoundError { message } if self.player.is_some() => {
                self.tell_user(format!("The other PC cannot send its sound: {message}"));
            }
            ControlMessage::MicData { .. } | ControlMessage::GamepadState { .. }
                if self.drivers_on_hold => {}
            ControlMessage::MicData { pcm } => {
                if self.mic_player.is_none() && !self.mic_refused {
                    if virtual_microphone().is_some() {
                        self.mic_player = Some(SoundPlayer::start(Output::VirtualMicrophone));
                    } else {
                        self.mic_refused = true;
                        self.send(ControlMessage::MicError {
                            message: "VB-CABLE is not installed on it. Open Yest KVM there and click Install in Settings, next to Receive a microphone".into(),
                        });
                    }
                }
                if let Some(player) = &self.mic_player {
                    player.push(&pcm);
                }
            }
            ControlMessage::MicStop => {
                self.mic_player = None;
                self.mic_refused = false;
            }
            ControlMessage::MicError { message } if self.mic_capture.is_some() => {
                self.mic_capture = None;
                self.tell_user(format!(
                    "The other PC cannot use this microphone: {message}."
                ));
            }
            ControlMessage::GamepadState { index, state } => {
                let shown = self
                    .virtual_pads
                    .as_ref()
                    .is_some_and(|pads| pads.apply((index, state)));
                if !shown && state.is_some() {
                    let session = Arc::clone(&self.session);
                    let pads = VirtualPads::start(move |message| {
                        let _ = session.send_control(ControlMessage::GamepadError { message });
                    });
                    pads.apply((index, state));
                    self.virtual_pads = Some(pads);
                }
            }
            ControlMessage::GamepadError { message } if self.pads.is_some() => {
                self.pads = None;
                self.tell_user(format!("The other PC cannot use this gamepad: {message}."));
            }
            ControlMessage::DriverStatus { drivers } => {
                self.peer_drivers = Some(drivers);
                let options = self.options;
                self.set_options(&options);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_core::PeerId;
    use kvm_proto::{FastDatagram, TransportError};
    use std::sync::Mutex;

    #[derive(Default)]
    struct Sent(Mutex<Vec<ControlMessage>>);

    impl TransportSession for Sent {
        fn peer_id(&self) -> PeerId {
            PeerId::from_bytes([1; 32])
        }

        fn send_fast_datagram(&self, _: FastDatagram) -> Result<(), TransportError> {
            Ok(())
        }

        fn send_control(&self, message: ControlMessage) -> Result<(), TransportError> {
            self.0.lock().unwrap().push(message);
            Ok(())
        }
    }

    fn link() -> (DeviceLink, Arc<Sent>, flume::Receiver<String>) {
        let sent = Arc::new(Sent::default());
        let (tx, problems) = flume::unbounded();
        (DeviceLink::new(sent.clone(), tx), sent, problems)
    }

    #[test]
    fn nothing_is_opened_or_sent_with_the_default_options() {
        let (mut link, sent, _problems) = link();
        link.set_options(&Options::default());
        link.set_gamepad_active(true);
        assert!(link.mic_capture.is_none() && link.pads.is_none() && link.player.is_none());
        assert!(sent.0.lock().unwrap().is_empty());
    }

    #[test]
    fn a_refused_microphone_is_told_once_and_can_be_tried_again() {
        let (mut link, sent, _problems) = link();
        if virtual_microphone().is_some() {
            return;
        }
        let packet = || ControlMessage::MicData { pcm: vec![0; 8] };
        let refusals = || sent.0.lock().unwrap().len();
        link.handle(packet());
        link.handle(packet());
        assert_eq!(refusals(), 1);
        link.handle(ControlMessage::MicStop);
        link.handle(packet());
        assert_eq!(refusals(), 2);
    }

    const NO_DRIVERS: DeviceDrivers = DeviceDrivers {
        microphone: false,
        gamepad: false,
    };
    const GAMEPAD_ONLY: DeviceDrivers = DeviceDrivers {
        microphone: false,
        gamepad: true,
    };

    #[test]
    fn devices_are_only_opened_while_the_other_pc_has_the_driver() {
        let (mut link, _sent, _problems) = link();
        let status = |drivers| ControlMessage::DriverStatus { drivers };
        link.handle(status(NO_DRIVERS));
        link.set_options(&Options {
            send_gamepad: true,
            send_microphone: true,
            ..Options::default()
        });
        assert!(link.pads.is_none() && link.mic_capture.is_none());
        link.handle(status(GAMEPAD_ONLY));
        assert!(link.pads.is_some());
        assert!(link.mic_capture.is_none(), "would record for nobody");
        link.handle(status(NO_DRIVERS));
        assert!(link.pads.is_none());
        // Turned off in the meantime: stays off.
        link.set_options(&Options::default());
        link.handle(status(GAMEPAD_ONLY));
        assert!(link.pads.is_none());
    }

    #[test]
    fn nothing_uses_a_driver_that_is_being_removed() {
        let (mut link, sent, _problems) = link();
        let told = || std::mem::take(&mut *sent.0.lock().unwrap());
        link.set_own_drivers(GAMEPAD_ONLY);
        link.set_own_drivers(GAMEPAD_ONLY);
        assert_eq!(
            told(),
            [ControlMessage::DriverStatus {
                drivers: GAMEPAD_ONLY
            }]
        );
        link.hold_drivers(true);
        assert_eq!(
            told(),
            [ControlMessage::DriverStatus {
                drivers: NO_DRIVERS
            }]
        );
        link.set_own_drivers(GAMEPAD_ONLY);
        link.handle(ControlMessage::MicData { pcm: vec![0; 8] });
        link.handle(ControlMessage::GamepadState {
            index: 0,
            state: Some(Default::default()),
        });
        assert!(link.mic_player.is_none() && link.virtual_pads.is_none());
        assert!(told().is_empty());
        link.hold_drivers(false);
        link.set_own_drivers(GAMEPAD_ONLY);
        assert_eq!(told().len(), 1);
    }

    #[test]
    fn errors_for_something_that_is_off_are_not_shown() {
        let (mut link, _sent, problems) = link();
        let message = || "x".to_string();
        for late in [
            ControlMessage::SoundError { message: message() },
            ControlMessage::MicError { message: message() },
            ControlMessage::GamepadError { message: message() },
        ] {
            link.handle(late);
        }
        assert!(problems.is_empty());
    }
}
