//! Sound between two connected PCs. Each PC asks for the other one's sound only while its user
//! wants to hear it.

use kvm_audio::{CaptureEvent, SoundCapture, SoundPlayer};
use kvm_proto::{ControlMessage, TransportSession};
use std::sync::Arc;

pub struct SoundLink {
    session: Arc<dyn TransportSession>,
    player: Option<SoundPlayer>,
    capture: Option<SoundCapture>,
}

impl SoundLink {
    pub fn new(session: Arc<dyn TransportSession>) -> Self {
        Self {
            session,
            player: None,
            capture: None,
        }
    }

    /// Starts or stops playing the other PC's sound here.
    pub fn set_wanted(&mut self, on: bool) {
        if on == self.player.is_some() {
            return;
        }
        self.player = on.then(SoundPlayer::start);
        let _ = self
            .session
            .send_control(ControlMessage::SoundRequest { on });
    }

    /// Returns what to tell the user when the other PC cannot send its sound.
    pub fn handle(&mut self, message: ControlMessage) -> Option<String> {
        match message {
            ControlMessage::SoundRequest { on } => {
                self.capture = on.then(|| {
                    let session = Arc::clone(&self.session);
                    SoundCapture::start(move |event| {
                        // Sound that does not fit in the send queue is late anyway.
                        let _ = session.send_control(match event {
                            CaptureEvent::Pcm(pcm) => {
                                ControlMessage::SoundData { pcm: pcm.to_vec() }
                            }
                            CaptureEvent::Failed(message) => ControlMessage::SoundError { message },
                        });
                    })
                });
                None
            }
            ControlMessage::SoundData { pcm } => {
                if let Some(player) = &self.player {
                    player.push(&pcm);
                }
                None
            }
            ControlMessage::SoundError { message } if self.player.is_some() => {
                Some(format!("The other PC cannot send its sound: {message}"))
            }
            _ => None,
        }
    }
}
