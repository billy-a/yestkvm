//! Sends keys, clicks and the wheel from a thread of its own.
//!
//! Windows shows each of them to every program that watches the keyboard or mouse, and waits up to
//! 300 ms for one that does not answer. The caller also moves the mouse, so it must not wait too.

use crate::{EmulatedInputEvent, EmulationError, InputEmulation};
use kvm_core::ModifierKey;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

/// How long the end of a session waits for keys that still have to be released.
const LAST_KEYS: Duration = Duration::from_secs(2);

/// Input that takes this long was held up by another program.
const HELD_UP: Duration = Duration::from_millis(80);
/// How often the log gets a line about that.
const TELL_EVERY: Duration = Duration::from_secs(10);

/// Collects input that was held up into a line for the log now and then.
#[derive(Default)]
struct HeldUp {
    count: u32,
    longest: Duration,
    told: Option<Instant>,
}

impl HeldUp {
    /// How many were held up since the last line and the longest time, when it is time for a line.
    fn note(&mut self, took: Duration, now: Instant) -> Option<(u32, Duration)> {
        if took < HELD_UP {
            return None;
        }
        self.count += 1;
        self.longest = self.longest.max(took);
        if self.told.is_some_and(|told| now - told < TELL_EVERY) {
            return None;
        }
        self.told = Some(now);
        Some((
            std::mem::take(&mut self.count),
            std::mem::take(&mut self.longest),
        ))
    }
}

enum Job {
    Event(EmulatedInputEvent),
    Release(Vec<ModifierKey>),
    Work(Box<dyn FnOnce() + Send>),
}

/// How many clicks, wheel steps and movements are in a queue. The sessions of a PC share it, as
/// they share the cursor.
#[derive(Clone, Debug, Default)]
pub struct MouseJobs(Arc<AtomicUsize>);

impl MouseJobs {
    fn add(&self) {
        self.0.fetch_add(1, Ordering::Release);
    }

    fn done(&self) {
        self.0.fetch_sub(1, Ordering::Release);
    }

    fn any(&self) -> bool {
        self.0.load(Ordering::Acquire) > 0
    }
}

/// Movement goes out right away, unless there is a click or wheel step in the queue, which belongs
/// to the place it was made at. Look at where the cursor is only when nothing is
/// [pending](InputEmulation::mouse_pending).
pub struct QueuedEmulation {
    direct: Box<dyn InputEmulation>,
    jobs: Option<Sender<Job>>,
    mouse_jobs: MouseJobs,
    finished: Receiver<()>,
}

impl QueuedEmulation {
    /// `queued` sends what waits in the queue and `direct` the rest.
    pub fn new(
        direct: Box<dyn InputEmulation>,
        mut queued: Box<dyn InputEmulation>,
        mouse_jobs: MouseJobs,
    ) -> Self {
        let (jobs, next) = channel();
        let (finish, finished) = channel();
        let waiting = mouse_jobs.clone();
        let spawned = std::thread::Builder::new()
            .name("yestkvm-input".into())
            .spawn(move || {
                let (mut keys, mut clicks) = (HeldUp::default(), HeldUp::default());
                for job in next {
                    match job {
                        Job::Event(event) => {
                            let start = Instant::now();
                            let sent = queued.emit(event);
                            let (what, held_up) = match event {
                                // Not which key: it may be part of a password.
                                EmulatedInputEvent::Key { .. } => ("keys", &mut keys),
                                _ => {
                                    waiting.done();
                                    ("clicks", &mut clicks)
                                }
                            };
                            if let Some((count, longest)) =
                                held_up.note(start.elapsed(), Instant::now())
                            {
                                tracing::warn!(
                                    what,
                                    count,
                                    ?longest,
                                    "Windows or a program that watches the input held it up"
                                );
                            }
                            if let Err(err) = sent {
                                tracing::warn!(%err, what, "input skipped (UIPI or desktop state)");
                            }
                        }
                        Job::Release(held) => {
                            if let Err(err) = queued.release_modifiers(&held) {
                                tracing::error!(%err, "held modifiers not released");
                            }
                        }
                        Job::Work(work) => work(),
                    }
                }
                drop(finish);
            });
        if let Err(err) = &spawned {
            tracing::error!(%err, "no thread for keys and clicks");
        }
        Self {
            direct,
            jobs: spawned.is_ok().then_some(jobs),
            mouse_jobs,
            finished,
        }
    }
}

impl InputEmulation for QueuedEmulation {
    fn emit(&mut self, event: EmulatedInputEvent) -> Result<(), EmulationError> {
        let moves = matches!(
            event,
            EmulatedInputEvent::MouseMoveDelta { .. } | EmulatedInputEvent::MouseMoveAbs { .. }
        );
        let Some(jobs) = &self.jobs else {
            return self.direct.emit(event);
        };
        if moves && !self.mouse_jobs.any() {
            return self.direct.emit(event);
        }
        let for_mouse = !matches!(event, EmulatedInputEvent::Key { .. });
        if for_mouse {
            self.mouse_jobs.add();
        }
        jobs.send(Job::Event(event)).map_err(|_| {
            if for_mouse {
                self.mouse_jobs.done();
            }
            EmulationError::Backend("the input thread is gone".into())
        })
    }

    fn mouse_pending(&self) -> bool {
        self.mouse_jobs.any()
    }

    fn release_modifiers(&mut self, held: &[ModifierKey]) -> Result<(), EmulationError> {
        match &self.jobs {
            Some(jobs) => jobs
                .send(Job::Release(held.to_vec()))
                .map_err(|_| EmulationError::Backend("the input thread is gone".into())),
            None => self.direct.release_modifiers(held),
        }
    }

    fn before_next(&mut self, work: Box<dyn FnOnce() + Send>) {
        match &self.jobs {
            Some(jobs) => drop(jobs.send(Job::Work(work))),
            None => work(),
        }
    }
}

impl Drop for QueuedEmulation {
    fn drop(&mut self) {
        // Nothing else lets go of a key that is still held down here.
        if self.jobs.take().is_some() {
            let _ = self.finished.recv_timeout(LAST_KEYS);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Writes down what it gets. Keys and clicks wait while the test holds `busy`.
    #[derive(Clone, Default)]
    struct Recorder {
        got: Arc<Mutex<Vec<String>>>,
        busy: Arc<Mutex<()>>,
    }

    impl Recorder {
        fn got(&self) -> Vec<String> {
            self.got.lock().unwrap().clone()
        }
    }

    impl InputEmulation for Recorder {
        fn emit(&mut self, event: EmulatedInputEvent) -> Result<(), EmulationError> {
            let name = match event {
                EmulatedInputEvent::Key { virtual_key, .. } => {
                    drop(self.busy.lock().unwrap());
                    format!("key {virtual_key}")
                }
                EmulatedInputEvent::MouseButton { button, .. } => {
                    drop(self.busy.lock().unwrap());
                    format!("click {button}")
                }
                EmulatedInputEvent::MouseMoveDelta { dx, .. } => format!("move {dx}"),
                other => format!("{other:?}"),
            };
            self.got.lock().unwrap().push(name);
            Ok(())
        }

        fn release_modifiers(&mut self, held: &[ModifierKey]) -> Result<(), EmulationError> {
            self.got
                .lock()
                .unwrap()
                .push(format!("release {}", held.len()));
            Ok(())
        }
    }

    fn queued(recorder: &Recorder) -> QueuedEmulation {
        QueuedEmulation::new(
            Box::new(recorder.clone()),
            Box::new(recorder.clone()),
            MouseJobs::default(),
        )
    }

    const fn key(virtual_key: u32) -> EmulatedInputEvent {
        EmulatedInputEvent::Key {
            scan_code: 0,
            virtual_key,
            pressed: true,
        }
    }

    const fn moved(dx: i32) -> EmulatedInputEvent {
        EmulatedInputEvent::MouseMoveDelta { dx, dy: 0 }
    }

    const CLICK: EmulatedInputEvent = EmulatedInputEvent::MouseButton {
        button: 1,
        pressed: true,
    };

    #[test]
    fn a_slow_key_does_not_hold_up_the_mouse() {
        let recorder = Recorder::default();
        let mut emulation = queued(&recorder);
        let busy = recorder.busy.lock().unwrap();
        emulation.emit(key(1)).unwrap();
        emulation
            .release_modifiers(&[ModifierKey::LeftCtrl])
            .unwrap();
        emulation.emit(moved(1)).unwrap();
        assert_eq!(recorder.got(), ["move 1"]);
        drop(busy);
        // The end of the session waits until every key is let go.
        drop(emulation);
        assert_eq!(recorder.got(), ["move 1", "key 1", "release 1"]);
    }

    #[test]
    fn slow_keys_get_a_line_now_and_then() {
        let ms = Duration::from_millis;
        let mut held_up = HeldUp::default();
        let start = Instant::now();
        assert_eq!(held_up.note(ms(2), start), None);
        assert_eq!(held_up.note(ms(300), start), Some((1, ms(300))));
        assert_eq!(held_up.note(ms(310), start + ms(500)), None);
        assert_eq!(held_up.note(ms(90), start + ms(900)), None);
        let later = start + TELL_EVERY;
        assert_eq!(held_up.note(ms(2), later), None);
        assert_eq!(held_up.note(ms(300), later), Some((3, ms(310))));
    }

    #[test]
    fn a_click_stays_where_it_was_made() {
        let recorder = Recorder::default();
        let mut emulation = queued(&recorder);
        let busy = recorder.busy.lock().unwrap();
        let looked = Arc::clone(&recorder.got);
        emulation.before_next(Box::new(move || {
            looked.lock().unwrap().push("focus".into())
        }));
        for event in [CLICK, moved(1), moved(2), key(3)] {
            emulation.emit(event).unwrap();
        }
        assert!(!recorder.got().contains(&"move 1".into()));
        assert!(emulation.mouse_pending());
        drop(busy);
        while emulation.mouse_pending() || recorder.got().len() < 5 {
            std::thread::sleep(Duration::from_millis(1));
        }
        // Nothing is waiting any more, so this one goes out at once again.
        emulation.emit(moved(4)).unwrap();
        assert_eq!(
            recorder.got(),
            ["focus", "click 1", "move 1", "move 2", "key 3", "move 4"]
        );
    }

    /// Another program watches the keyboard and stops answering. Sends unused keys and movements
    /// by nothing.
    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "real keys are slow for a second: cargo test -p kvm-input-emulation -- --ignored a_program_that_hangs"]
    fn a_program_that_hangs_does_not_hold_up_the_mouse() {
        use crate::windows::{WindowsInputEmulation, YESTKVM_INJECT_TAG};
        use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CallNextHookEx, KBDLLHOOKSTRUCT, MSG, PM_REMOVE, PeekMessageW, SetWindowsHookExW,
            UnhookWindowsHookEx, WH_KEYBOARD_LL,
        };

        unsafe extern "system" fn hangs(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
            // SAFETY: Windows passes a `KBDLLHOOKSTRUCT` when `code` is not negative.
            unsafe {
                if code >= 0
                    && (*(lparam.0 as *const KBDLLHOOKSTRUCT)).dwExtraInfo == YESTKVM_INJECT_TAG
                {
                    std::thread::sleep(Duration::from_millis(400));
                }
                CallNextHookEx(None, code, wparam, lparam)
            }
        }

        let (ready, hooked) = channel();
        std::thread::spawn(move || {
            // SAFETY: Installs, serves and removes the hook on this one thread.
            unsafe {
                let module = GetModuleHandleW(None).unwrap();
                let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(hangs), Some(module.into()), 0);
                ready.send(()).unwrap();
                let start = Instant::now();
                let mut msg = MSG::default();
                while start.elapsed() < Duration::from_millis(2500) {
                    let _ = PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE);
                    std::thread::sleep(Duration::from_millis(1));
                }
                let _ = UnhookWindowsHookEx(hook.unwrap());
            }
        });
        hooked.recv().unwrap();

        let start = Instant::now();
        WindowsInputEmulation::new().emit(key(0xE8)).unwrap();
        println!("a key on this thread: {:?}", start.elapsed());
        assert!(start.elapsed() > Duration::from_millis(250));

        let mut emulation = QueuedEmulation::new(
            Box::new(WindowsInputEmulation::new()),
            Box::new(WindowsInputEmulation::new()),
            MouseJobs::default(),
        );
        for _ in 0..2 {
            emulation.emit(key(0xE8)).unwrap();
        }
        let mut longest = Duration::ZERO;
        for _ in 0..100 {
            let start = Instant::now();
            emulation.emit(moved(0)).unwrap();
            longest = longest.max(start.elapsed());
            std::thread::sleep(Duration::from_millis(2));
        }
        println!("moving meanwhile: {longest:?} at most");
        drop(emulation);
        assert!(longest < Duration::from_millis(40), "{longest:?}");
    }
}
