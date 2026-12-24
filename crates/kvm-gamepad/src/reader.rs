use crate::{MAX_PADS, PadChange, PadState};

/// Turns what the gamepads report into the changes worth sending.
#[derive(Default)]
pub struct Changes {
    sent: [Option<PadState>; MAX_PADS],
}

impl Changes {
    /// `now` is the state of each gamepad, `None` when it is not there. While not `active` every
    /// gamepad that was sent is let go once, so no button stays down on the other PC.
    pub fn update(
        &mut self,
        active: bool,
        now: &[Option<PadState>; MAX_PADS],
        mut on_change: impl FnMut(PadChange),
    ) {
        for (index, (sent, now)) in self.sent.iter_mut().zip(now).enumerate() {
            let wanted = match (active, *now, *sent) {
                (true, now, _) => now,
                (false, _, Some(_)) => Some(PadState::default()),
                (false, _, None) => None,
            };
            if wanted != *sent {
                *sent = wanted;
                on_change((index as u8, wanted));
            }
        }
    }

    pub fn is_sent(&self, index: usize) -> bool {
        self.sent[index].is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_changes_are_sent_and_buttons_are_let_go_when_control_moves_away() {
        let mut changes = Changes::default();
        let mut step = |active, now: Option<PadState>| {
            let mut out = Vec::new();
            changes.update(active, &[None, now, None, None], |c| out.push(c));
            out
        };
        let held = PadState {
            buttons: 0x1000,
            ..PadState::default()
        };
        let idle = PadState::default();
        assert_eq!(step(false, Some(held)), [], "nobody asked for it yet");
        assert_eq!(step(true, Some(held)), [(1, Some(held))]);
        assert_eq!(step(true, Some(held)), []);
        assert_eq!(step(false, Some(held)), [(1, Some(idle))]);
        assert_eq!(step(false, Some(held)), []);
        assert_eq!(step(true, Some(held)), [(1, Some(held))]);
        assert_eq!(step(true, None), [(1, None)]);
        assert_eq!(step(false, None), []);
    }
}
