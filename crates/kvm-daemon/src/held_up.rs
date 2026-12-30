//! Tells the log what the session was doing when it held up the mouse.

use std::cell::Cell;
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
struct Steps {
    now: (&'static str, Option<Instant>),
    longest: (&'static str, Duration),
}

thread_local! {
    static STEPS: Cell<Steps> = const {
        Cell::new(Steps {
            now: ("", None),
            longest: ("", Duration::ZERO),
        })
    };
}

/// Names what this thread does from here on, until the next name.
pub fn step(name: &'static str) {
    let now = Instant::now();
    let mut steps = STEPS.get();
    if let (last, Some(since)) = steps.now {
        let took = now - since;
        if took > steps.longest.1 {
            steps.longest = (last, took);
        }
    }
    steps.now = (name, Some(now));
    STEPS.set(steps);
}

/// Forgets the steps so far.
pub fn start() {
    STEPS.set(Steps {
        now: ("waiting", Some(Instant::now())),
        longest: ("", Duration::ZERO),
    });
}

/// The step since [`start`] that took longest.
pub fn longest() -> (&'static str, Duration) {
    step("");
    STEPS.get().longest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_longest_step_is_named() {
        start();
        step("quick");
        step("slow");
        std::thread::sleep(Duration::from_millis(30));
        step("quick again");
        let (name, took) = longest();
        assert_eq!(name, "slow");
        assert!(took >= Duration::from_millis(30));

        start();
        assert_ne!(longest().0, "slow");
    }
}
