//! Shares the one input capture of this PC between the sessions with several other PCs.
//!
//! Windows only lets us capture input once, and the mouse and keyboard can only be on one PC at a
//! time. The session that has them holds the turn, and everything captured goes to it.

use crate::{CaptureConfig, CaptureError, CapturedInputEvent, InputCapture};
use kvm_core::{Hotkey, LockFreeDeltaCoalescer};
use std::sync::{Arc, Mutex, MutexGuard};

type MakeCapture = Box<dyn Fn() -> Box<dyn InputCapture> + Send + Sync>;

#[derive(Clone)]
pub struct InputHub(Arc<Shared>);

struct Shared {
    make: MakeCapture,
    coalescer: Arc<LockFreeDeltaCoalescer>,
    cursor: SharedCursor,
    state: Mutex<State>,
}

/// What every session has to know about the cursor of this PC.
#[derive(Debug, Default)]
pub struct CursorPlaces {
    /// Where it was before it was parked for one of the other PCs.
    pub home: Option<(i32, i32)>,
    /// The corner where it was parked, until it is seen elsewhere.
    pub waits_at: Option<(i32, i32)>,
}

pub type SharedCursor = Arc<Mutex<CursorPlaces>>;

#[derive(Default)]
struct State {
    capture: Option<Box<dyn InputCapture>>,
    seats: Vec<(u64, flume::Sender<CapturedInputEvent>)>,
    last_id: u64,
    turn: Option<u64>,
    /// The session that has the Alt+Tab switcher.
    main: Option<u64>,
}

impl State {
    fn send(&self, to: Option<u64>, event: CapturedInputEvent) {
        for (_, tx) in self.seats.iter().filter(|(id, _)| Some(*id) == to) {
            let _ = tx.send(event);
        }
    }

    fn set_turn(&mut self, turn: Option<u64>) {
        let before = std::mem::replace(&mut self.turn, turn);
        if before != turn {
            self.send(before, CapturedInputEvent::TurnLost);
        }
        if let Some(capture) = &mut self.capture {
            capture.set_forwarding_active(turn.is_some());
        }
    }
}

impl InputHub {
    pub fn new(make: impl Fn() -> Box<dyn InputCapture> + Send + Sync + 'static) -> Self {
        Self(Arc::new(Shared {
            make: Box::new(make),
            coalescer: Arc::default(),
            cursor: SharedCursor::default(),
            state: Mutex::default(),
        }))
    }

    /// The capture for one more session.
    pub fn seat(&self) -> Seat {
        let mut state = self.0.lock();
        state.last_id += 1;
        Seat {
            hub: Arc::clone(&self.0),
            id: state.last_id,
        }
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("input hub poisoned")
    }

    fn route(&self, event: CapturedInputEvent) {
        let state = self.lock();
        match event {
            CapturedInputEvent::MouseDelta { dx, dy } => self.coalescer.push_delta(dx, dy),
            CapturedInputEvent::MouseButton { .. }
            | CapturedInputEvent::MouseWheel { .. }
            | CapturedInputEvent::Key { .. }
                if state.turn.is_some() =>
            {
                state.send(state.turn, event);
            }
            CapturedInputEvent::SwitchPc => {
                let at = |seat| state.seats.iter().position(|(id, _)| Some(*id) == seat);
                // This PC, then every other PC in turn, then this PC again.
                let next = match at(state.turn) {
                    Some(i) if i + 1 < state.seats.len() => i + 1,
                    Some(i) => i,
                    None => 0,
                };
                state.send(state.seats.get(next).map(|(id, _)| *id), event);
            }
            CapturedInputEvent::OverlayTrigger
            | CapturedInputEvent::OverlayNavigate { .. }
            | CapturedInputEvent::OverlayQueryChar(_)
            | CapturedInputEvent::OverlayBackspace
            | CapturedInputEvent::OverlayCommit
            | CapturedInputEvent::OverlayCancel => state.send(state.main, event),
            _ => {
                for (_, tx) in &state.seats {
                    let _ = tx.send(event);
                }
            }
        }
    }
}

/// What one session sees of the capture.
#[derive(Clone)]
pub struct Seat {
    hub: Arc<Shared>,
    id: u64,
}

impl Seat {
    pub fn has_turn(&self) -> bool {
        self.hub.lock().turn == Some(self.id)
    }

    /// The mouse and keyboard are on the PC of another session.
    pub fn other_has_turn(&self) -> bool {
        self.hub.lock().turn.is_some_and(|id| id != self.id)
    }

    /// Brings the mouse and keyboard back from the PC of another session.
    pub fn end_other_turn(&self) {
        let mut state = self.hub.lock();
        if state.turn != Some(self.id) {
            state.set_turn(None);
        }
    }

    /// Passes input from the PC of this session on to the one that has the turn, as if it was made
    /// here. False when no other session has it.
    pub fn relay(&self, event: CapturedInputEvent) -> bool {
        if !self.other_has_turn() {
            return false;
        }
        self.hub.route(event);
        true
    }

    /// Gives this session the Alt+Tab switcher.
    pub fn make_main(&self) {
        self.hub.lock().main = Some(self.id);
    }

    pub fn is_main(&self) -> bool {
        self.hub.lock().main == Some(self.id)
    }

    pub fn coalescer(&self) -> Arc<LockFreeDeltaCoalescer> {
        Arc::clone(&self.hub.coalescer)
    }

    pub fn cursor(&self) -> SharedCursor {
        Arc::clone(&self.hub.cursor)
    }

    fn with_capture(&self, only_main: bool, change: impl FnOnce(&mut dyn InputCapture)) {
        let mut state = self.hub.lock();
        if only_main && state.main != Some(self.id) {
            return;
        }
        if let Some(capture) = &mut state.capture {
            change(capture.as_mut());
        }
    }
}

impl InputCapture for Seat {
    /// Movement goes to [`Self::coalescer`], which all sessions share.
    fn start(
        &mut self,
        config: CaptureConfig,
        _: Arc<LockFreeDeltaCoalescer>,
    ) -> Result<flume::Receiver<CapturedInputEvent>, CaptureError> {
        let mut state = self.hub.lock();
        if state.seats.iter().any(|(id, _)| *id == self.id) {
            return Err(CaptureError::AlreadyRunning);
        }
        if state.capture.is_none() {
            let mut capture = (self.hub.make)();
            // The main session turns it on. Without one nobody would open the switcher.
            let config = CaptureConfig {
                swallow_alt_tab: false,
                ..config
            };
            let events = capture.start(config, self.coalescer())?;
            state.capture = Some(capture);
            let hub = Arc::downgrade(&self.hub);
            std::thread::spawn(move || {
                while let Ok(event) = events.recv() {
                    let Some(hub) = hub.upgrade() else { return };
                    hub.route(event);
                }
            });
        }
        let (tx, rx) = flume::unbounded();
        state.seats.push((self.id, tx));
        Ok(rx)
    }

    fn set_forwarding_active(&mut self, active: bool) {
        let mut state = self.hub.lock();
        if active {
            state.set_turn(Some(self.id));
        } else if state.turn == Some(self.id) {
            state.turn = None;
            state.set_turn(None);
        }
    }

    fn set_overlay_active(&mut self, active: bool) {
        self.with_capture(true, |c| c.set_overlay_active(active));
    }

    fn set_swallow_alt_tab(&mut self, swallow: bool) {
        self.with_capture(true, |c| c.set_swallow_alt_tab(swallow));
    }

    fn set_hotkeys(&mut self, switch_pc: Option<Hotkey>, toggle_lock: Option<Hotkey>) {
        self.with_capture(false, |c| c.set_hotkeys(switch_pc, toggle_lock));
    }

    fn stop(&mut self) -> Result<(), CaptureError> {
        self.set_forwarding_active(false);
        let mut state = self.hub.lock();
        state.seats.retain(|(id, _)| *id != self.id);
        if state.main.take_if(|id| *id == self.id).is_some()
            && let Some(capture) = &mut state.capture
        {
            capture.set_overlay_active(false);
            capture.set_swallow_alt_tab(false);
        }
        if !state.seats.is_empty() {
            return Ok(());
        }
        // Still locked, so that a new session doesn't start capturing before this one stopped.
        state
            .capture
            .take()
            .map_or(Ok(()), |mut capture| capture.stop())
    }

    fn seat(&self) -> Option<Seat> {
        Some(self.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Stands in for the hook of Windows.
    struct Hook(flume::Receiver<CapturedInputEvent>, Arc<Mutex<bool>>);

    impl InputCapture for Hook {
        fn start(
            &mut self,
            config: CaptureConfig,
            _: Arc<LockFreeDeltaCoalescer>,
        ) -> Result<flume::Receiver<CapturedInputEvent>, CaptureError> {
            self.set_swallow_alt_tab(config.swallow_alt_tab);
            Ok(self.0.clone())
        }

        fn set_forwarding_active(&mut self, _: bool) {}

        fn set_swallow_alt_tab(&mut self, swallow: bool) {
            *self.1.lock().unwrap() = swallow;
        }

        fn stop(&mut self) -> Result<(), CaptureError> {
            Ok(())
        }
    }

    const KEY: CapturedInputEvent = CapturedInputEvent::Key {
        scan_code: 30,
        virtual_key: 65,
        pressed: true,
    };

    type Events = flume::Receiver<CapturedInputEvent>;

    fn next(events: &Events) -> CapturedInputEvent {
        events.recv_timeout(Duration::from_secs(5)).expect("event")
    }

    fn three_pcs() -> (flume::Sender<CapturedInputEvent>, [(Seat, Events); 2]) {
        three_pcs_with(Arc::default())
    }

    fn three_pcs_with(
        alt_tab: Arc<Mutex<bool>>,
    ) -> (flume::Sender<CapturedInputEvent>, [(Seat, Events); 2]) {
        let (hook, events) = flume::unbounded();
        let hub = InputHub::new(move || Box::new(Hook(events.clone(), alt_tab.clone())));
        let seats = [(); 2].map(|()| {
            let mut seat = hub.seat();
            let events = seat
                .start(CaptureConfig::default(), Arc::default())
                .unwrap();
            (seat, events)
        });
        (hook, seats)
    }

    #[test]
    fn input_goes_to_the_session_that_has_the_turn() {
        let (hook, [(mut b, b_events), (mut c, c_events)]) = three_pcs();
        b.set_forwarding_active(true);
        hook.send(KEY).unwrap();
        assert_eq!(next(&b_events), KEY);

        c.set_forwarding_active(true);
        assert_eq!(next(&b_events), CapturedInputEvent::TurnLost);
        assert!(!b.has_turn() && b.other_has_turn());
        // A late release by the one that lost it must not end the turn of the other.
        b.set_forwarding_active(false);
        assert!(c.has_turn());
        hook.send(KEY).unwrap();
        assert_eq!(next(&c_events), KEY);
        assert!(b_events.is_empty());

        c.stop().unwrap();
        assert!(!b.other_has_turn(), "a closed session keeps nothing");
    }

    #[test]
    fn windows_keeps_its_own_alt_tab_unless_the_main_session_takes_it() {
        let taken = Arc::new(Mutex::new(false));
        let (_hook, [(mut b, _), (mut c, _)]) = three_pcs_with(taken.clone());
        assert!(!*taken.lock().unwrap(), "nobody is the main one yet");
        c.make_main();
        b.set_swallow_alt_tab(true);
        assert!(!*taken.lock().unwrap(), "b is not the main one");
        c.set_swallow_alt_tab(true);
        assert!(*taken.lock().unwrap());
        c.stop().unwrap();
        assert!(!*taken.lock().unwrap(), "nobody would open the switcher");
        assert!(!b.is_main());
    }

    #[test]
    fn the_switch_shortcut_goes_round_all_pcs() {
        let (hook, [(mut b, b_events), (mut c, c_events)]) = three_pcs();
        let press = || hook.send(CapturedInputEvent::SwitchPc).unwrap();
        press();
        assert_eq!(next(&b_events), CapturedInputEvent::SwitchPc);
        b.set_forwarding_active(true);
        press();
        assert_eq!(next(&c_events), CapturedInputEvent::SwitchPc);
        c.set_forwarding_active(true);
        press();
        // The last one brings the mouse back to this PC.
        assert_eq!(next(&c_events), CapturedInputEvent::SwitchPc);
        assert_eq!(next(&b_events), CapturedInputEvent::TurnLost);
        assert!(b_events.is_empty());
    }

    #[test]
    fn input_from_a_pc_that_controls_this_one_is_passed_on() {
        let (_hook, [(b, _), (mut c, c_events)]) = three_pcs();
        assert!(!b.relay(KEY), "the mouse is on this PC");
        c.set_forwarding_active(true);
        assert!(b.relay(KEY));
        assert_eq!(next(&c_events), KEY);
        assert!(b.relay(CapturedInputEvent::MouseDelta { dx: 3, dy: -2 }));
        let moved = c.coalescer().drain();
        assert_eq!((moved.dx, moved.dy), (3, -2));
        b.end_other_turn();
        assert_eq!(next(&c_events), CapturedInputEvent::TurnLost);
        assert!(!c.has_turn());
    }
}
