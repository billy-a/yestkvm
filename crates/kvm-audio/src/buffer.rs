use crate::{FRAME_BYTES, SAMPLE_RATE};
use std::collections::VecDeque;

const fn frames(ms: u32) -> usize {
    (SAMPLE_RATE / 1000 * ms) as usize
}

/// Sound that has arrived but is not played yet. Keeps enough to ride out an uneven network
/// and little enough that sound stays in time with the picture.
#[derive(Default)]
pub struct JitterBuffer {
    queue: VecDeque<[i16; 2]>,
    playing: bool,
}

impl JitterBuffer {
    /// Playing starts, also after running empty, once this much is there.
    const START: usize = frames(60);
    /// Below and above these the speed changes by at most 1 %, because the sound clocks of two
    /// PCs never run equally fast.
    const LOW: usize = frames(30);
    const HIGH: usize = frames(100);
    /// Above this the oldest sound is thrown away at once.
    const MAX: usize = frames(250);

    pub fn push(&mut self, pcm: &[u8]) {
        self.queue
            .extend(pcm.as_chunks::<FRAME_BYTES>().0.iter().map(|b| {
                [
                    i16::from_le_bytes([b[0], b[1]]),
                    i16::from_le_bytes([b[2], b[3]]),
                ]
            }));
        if self.queue.len() > Self::MAX {
            let extra = self.queue.len() - Self::START;
            self.queue.drain(..extra);
        }
    }

    /// Fills `out` with the next sound, or with silence when there is none.
    pub fn fill(&mut self, out: &mut [[i16; 2]]) {
        if !self.playing && self.queue.len() >= Self::START {
            // Whatever piled up while the output was opening would stay as a delay.
            self.queue.drain(..self.queue.len() - Self::START);
            self.playing = true;
        }
        let level = self.queue.len();
        // Every hundredth sample is skipped or played twice while the level is off.
        const STEP: usize = 100;
        let mut last = [0; 2];
        for (i, frame) in out.iter_mut().enumerate() {
            if !self.playing {
                *frame = [0; 2];
                continue;
            }
            let adjust = i % STEP == STEP - 1;
            if adjust && level > Self::HIGH {
                self.queue.pop_front();
            }
            if !(adjust && level < Self::LOW) {
                match self.queue.pop_front() {
                    Some(next) => last = next,
                    None => {
                        self.playing = false;
                        last = [0; 2];
                    }
                }
            }
            *frame = last;
        }
    }

    pub fn queued_ms(&self) -> usize {
        self.queue.len() / frames(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(from: usize, count: usize) -> Vec<u8> {
        (from..from + count)
            .flat_map(|i| {
                let v = (i % 30_000) as i16 + 1;
                [v.to_le_bytes(), (-v).to_le_bytes()].concat()
            })
            .collect()
    }

    #[test]
    fn sound_plays_in_order_after_a_short_wait() {
        let mut buffer = JitterBuffer::default();
        let mut out = vec![[9i16; 2]; frames(10)];
        buffer.push(&tone(0, frames(50)));
        buffer.fill(&mut out);
        assert!(out.iter().all(|f| *f == [0; 2]), "started too early");
        buffer.push(&tone(frames(50), frames(20)));
        buffer.fill(&mut out);
        let first = frames(10) as i16;
        let want: Vec<_> = (first + 1..=first * 2).map(|v| [v, -v]).collect();
        assert_eq!(out, want);
    }

    #[test]
    fn running_empty_gives_silence_until_enough_arrived_again() {
        let mut buffer = JitterBuffer::default();
        buffer.push(&tone(0, frames(60)));
        let mut out = vec![[0i16; 2]; frames(100)];
        buffer.fill(&mut out);
        assert_eq!(out[frames(99)], [0; 2]);
        buffer.push(&tone(0, frames(20)));
        buffer.fill(&mut out);
        assert!(out.iter().all(|f| *f == [0; 2]));
        buffer.push(&tone(0, frames(40)));
        buffer.fill(&mut out);
        assert_ne!(out[0], [0; 2]);
    }

    #[test]
    fn delay_stays_short_with_a_faster_sender_and_after_a_burst() {
        let mut buffer = JitterBuffer::default();
        let mut out = vec![[0i16; 2]; frames(10)];
        // Half a percent faster is far more than two real sound cards differ.
        for _ in 0..10_000 {
            buffer.push(&tone(0, frames(10) + 2));
            buffer.fill(&mut out);
        }
        assert!(buffer.queued_ms() <= 115, "{} ms", buffer.queued_ms());
        buffer.push(&tone(0, frames(2000)));
        assert!(buffer.queued_ms() <= 250, "{} ms", buffer.queued_ms());
    }

    #[test]
    fn a_slower_sender_does_not_run_the_buffer_empty() {
        let mut buffer = JitterBuffer::default();
        let mut out = vec![[0i16; 2]; frames(10)];
        buffer.push(&tone(0, frames(60)));
        for _ in 0..10_000 {
            buffer.push(&tone(0, frames(10) - 2));
            buffer.fill(&mut out);
            assert!(buffer.playing);
        }
    }
}
