//! Keeps the bitrate of a stream just below what the network takes.
//!
//! The video goes over TCP, so a network that is too slow shows as writes that wait. How many
//! bytes still got through in that time is what the network can do.

use std::time::{Duration, Instant};

/// How often the bitrate may change.
pub const WINDOW: Duration = Duration::from_millis(250);
/// Never below this, or text gets unreadable. Frames are skipped instead.
const LOWEST_KBPS: u32 = 1_000;
/// How long to stay below a rate that was too much before trying it again.
const REMEMBER: Duration = Duration::from_secs(5);

/// What the sender did since the last look.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct LinkUse {
    pub bytes: u64,
    /// Time spent waiting for the network to take them.
    pub waited: Duration,
}

#[derive(Debug)]
pub struct RateControl {
    /// The bitrate the user picked.
    most: u32,
    current: u32,
    window_start: Instant,
    /// The network took no more than this, and when that was.
    too_much: Option<(u32, Instant)>,
}

impl RateControl {
    pub fn new(most_kbps: u32, now: Instant) -> Self {
        Self {
            most: most_kbps,
            current: most_kbps,
            window_start: now,
            too_much: None,
        }
    }

    pub const fn kbps(&self) -> u32 {
        self.current
    }

    /// The user picked another bitrate. Starts there, and backs off again if it is too much.
    pub fn set_most(&mut self, most_kbps: u32) {
        self.most = most_kbps;
        self.current = most_kbps;
        self.too_much = None;
    }

    /// Whether it is time for [`Self::update`].
    pub fn due(&self, now: Instant) -> bool {
        now.duration_since(self.window_start) >= WINDOW
    }

    /// Takes what was sent since the last call. Returns the bitrate if it changed.
    pub fn update(&mut self, now: Instant, used: LinkUse) -> Option<u32> {
        let window = now.duration_since(self.window_start);
        self.window_start = now;
        let secs = window.as_secs_f64().max(0.001);
        let sent = (used.bytes as f64 * 8.0 / secs / 1000.0) as u32;
        let waiting = used.waited.as_secs_f64() / secs;
        if self
            .too_much
            .is_some_and(|(_, at)| now.duration_since(at) > REMEMBER)
        {
            self.too_much = None;
        }
        let floor = LOWEST_KBPS.min(self.most);
        let next = if waiting > 0.5 {
            self.too_much = Some((sent, now));
            // Low enough that what is queued by now can drain. Exact tiles can fill a network that
            // takes far more than the video.
            (sent * 4 / 5).min(self.current)
        } else if waiting < 0.15 && sent >= self.current / 2 {
            // A still window says nothing about the network, so only a busy one goes up. Close to
            // what was too much, frames would wait in line, so it stays a little below that until
            // it is time to try again. An encoder can need less than its bitrate, so what was sent
            // counts.
            let faster = self.current + self.current / 4;
            self.too_much.map_or(faster, |(kbps, _)| {
                let room = f64::from(kbps) * 0.9 / f64::from(sent.max(1));
                faster.min((f64::from(self.current) * room.max(1.0)) as u32)
            })
        } else {
            self.current
        }
        .clamp(floor, self.most);
        (next != self.current).then(|| {
            self.current = next;
            next
        })
    }
}

/// Bytes the system may queue for a stream of `kbps`. Without a limit Windows queues seconds of
/// video on a slow network, which all has to arrive before the newest frame.
pub const fn send_buffer_bytes(kbps: u32) -> u32 {
    let bytes = kbps / 8 * 40;
    if bytes < 16 * 1024 {
        16 * 1024
    } else if bytes > 256 * 1024 {
        256 * 1024
    } else {
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A network that takes `kbps`, used at the current bitrate for `secs`.
    fn run(control: &mut RateControl, now: &mut Instant, kbps: u32, secs: u64) -> Vec<u32> {
        run_with(control, now, kbps, secs, 100)
    }

    /// The same with an encoder that needs only `percent` of the bitrate it may use.
    fn run_with(
        control: &mut RateControl,
        now: &mut Instant,
        kbps: u32,
        secs: u64,
        percent: u32,
    ) -> Vec<u32> {
        let mut rates = Vec::new();
        for _ in 0..secs * 4 {
            *now += WINDOW;
            assert!(control.due(*now));
            let made = control.kbps() * percent / 100;
            let sent = made.min(kbps);
            let waited = if made > kbps {
                WINDOW * 9 / 10
            } else {
                Duration::ZERO
            };
            let bytes = u64::from(sent) * 1000 / 8 / 4;
            control.update(*now, LinkUse { bytes, waited });
            rates.push(control.kbps());
        }
        rates
    }

    #[test]
    fn follows_the_network_down_and_up_again() {
        let mut now = Instant::now();
        let mut control = RateControl::new(12_000, now);
        assert_eq!(run(&mut control, &mut now, 100_000, 2), [12_000; 8]);

        let slow = run(&mut control, &mut now, 4_000, 20);
        assert!(slow[0] < 4_000, "backs off at once: {slow:?}");
        let average = slow.iter().sum::<u32>() / slow.len() as u32;
        assert!((3_200..4_200).contains(&average), "{average}: {slow:?}");
        let stuck = slow.iter().filter(|r| **r > 4_000).count();
        assert!(stuck * 10 < slow.len(), "stuck {stuck} times: {slow:?}");

        let back = run(&mut control, &mut now, 100_000, 6);
        assert_eq!(*back.last().unwrap(), 12_000);
    }

    #[test]
    fn an_encoder_below_its_bitrate_does_not_hide_the_limit() {
        let mut now = Instant::now();
        let mut control = RateControl::new(12_000, now);
        let slow = run_with(&mut control, &mut now, 4_000, 20, 55);
        let sent = |rate: &u32| rate * 55 / 100;
        let average = slow.iter().map(sent).sum::<u32>() / slow.len() as u32;
        assert!((3_200..4_200).contains(&average), "{average}: {slow:?}");
        let stuck = slow.iter().filter(|r| sent(r) > 4_000).count();
        assert!(stuck * 10 < slow.len(), "stuck {stuck} times: {slow:?}");
    }

    #[test]
    fn a_still_window_keeps_the_bitrate() {
        let mut now = Instant::now();
        let mut control = RateControl::new(12_000, now);
        run(&mut control, &mut now, 2_000, 2);
        let before = control.kbps();
        for _ in 0..40 {
            now += WINDOW;
            assert_eq!(control.update(now, LinkUse::default()), None);
        }
        assert_eq!(control.kbps(), before);
    }

    #[test]
    fn a_dead_network_stops_at_the_lowest_bitrate() {
        let mut now = Instant::now();
        let mut control = RateControl::new(12_000, now);
        run(&mut control, &mut now, 10, 5);
        assert_eq!(control.kbps(), LOWEST_KBPS);
        control.set_most(1_000);
        assert_eq!(control.kbps(), 1_000);
    }
}
