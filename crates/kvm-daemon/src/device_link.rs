//! Sound, microphone and gamepads between two connected PCs.
//!
//! Sound is asked for by the PC that plays it. The microphone and the gamepads are only ever
//! sent by the PC they are plugged into, after its own user turned that on.

use kvm_audio::{CaptureEvent, Output, SoundCapture, SoundPlayer, Source, virtual_microphone};
use kvm_core::Options;
use kvm_gamepad::{PadReader, VirtualPads};
use kvm_proto::{ControlMessage, TransportSession};
use std::sync::Arc;

pub struct DeviceLink {
    session: Arc<dyn TransportSession>,
    options: Options,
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

    /// Lets go of the drivers while one is removed. Afterwards, or when there is a new one, the
    /// other PC can try again.
    pub fn hold_drivers(&mut self, hold: bool) {
        self.drivers_on_hold = hold;
        self.mic_player = None;
        self.virtual_pads = None;
        self.mic_refused = false;
        if !hold {
            self.send(ControlMessage::DriverReady);
        }
    }

    pub fn set_options(&mut self, options: &Options) {
        self.options = *options;
        if options.play_peer_sound != self.player.is_some() {
            let on = options.play_peer_sound;
            self.player = on.then(|| SoundPlayer::start(Output::Speakers));
            self.send(ControlMessage::SoundRequest { on });
        }
        if options.send_microphone != self.mic_capture.is_some() {
            self.mic_capture = options.send_microphone.then(|| {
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
            if !options.send_microphone {
                self.send(ControlMessage::MicStop);
            }
        }
        if options.send_gamepad != self.pads.is_some() {
            self.pads = options.send_gamepad.then(|| {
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
                            message: "VB-CABLE is not installed on it. Open Yest KVM there and click Install under Settings > Drivers".into(),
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
            ControlMessage::DriverReady => {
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

    #[test]
    fn a_new_driver_makes_the_other_pc_send_again() {
        let (mut link, _sent, problems) = link();
        link.set_options(&Options {
            send_gamepad: true,
            ..Options::default()
        });
        link.handle(ControlMessage::GamepadError {
            message: "no driver".into(),
        });
        assert!(link.pads.is_none());
        assert_eq!(problems.len(), 1);
        link.handle(ControlMessage::DriverReady);
        assert!(link.pads.is_some());
        // Turned off in the meantime: stays off.
        link.set_options(&Options::default());
        link.handle(ControlMessage::DriverReady);
        assert!(link.pads.is_none());
    }

    #[test]
    fn nothing_uses_a_driver_that_is_being_removed() {
        let (mut link, sent, _problems) = link();
        link.hold_drivers(true);
        link.handle(ControlMessage::MicData { pcm: vec![0; 8] });
        link.handle(ControlMessage::GamepadState {
            index: 0,
            state: Some(Default::default()),
        });
        assert!(link.mic_player.is_none() && link.virtual_pads.is_none());
        assert!(sent.0.lock().unwrap().is_empty());
        link.hold_drivers(false);
        assert_eq!(*sent.0.lock().unwrap(), [ControlMessage::DriverReady]);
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
