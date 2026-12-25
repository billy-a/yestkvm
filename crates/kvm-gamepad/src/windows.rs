use crate::reader::Changes;
use crate::{MAX_PADS, PadChange, PadState};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};
use vigem_client::{Client, Error, TargetId, XButtons, XGamepad, Xbox360Wired};
use windows::Win32::UI::Input::XboxController::{XINPUT_STATE, XInputGetState};

/// Slots taken by our own virtual gamepads, one bit each. Reading one back would send the other
/// PC its own gamepad.
static VIRTUAL_SLOTS: AtomicU8 = AtomicU8::new(0);

const POLL: Duration = Duration::from_millis(4);
const IDLE_POLL: Duration = Duration::from_millis(50);
/// Asking for a gamepad that is not there is slow, so it happens rarely.
const LOOK_FOR_NEW: Duration = Duration::from_secs(1);

fn read(index: u32) -> Option<PadState> {
    let mut state = XINPUT_STATE::default();
    // SAFETY: Writes one state into a local.
    if unsafe { XInputGetState(index, &mut state) } != 0 {
        return None;
    }
    let pad = state.Gamepad;
    Some(PadState {
        buttons: pad.wButtons.0,
        left_trigger: pad.bLeftTrigger,
        right_trigger: pad.bRightTrigger,
        left_stick: (pad.sThumbLX, pad.sThumbLY),
        right_stick: (pad.sThumbRX, pad.sThumbRY),
    })
}

/// Reads the gamepads of this PC while it is active.
pub struct PadReader {
    stop: Arc<AtomicBool>,
    active: Arc<AtomicBool>,
}

impl PadReader {
    /// `on_change` runs on the reading thread.
    pub fn start(mut on_change: impl FnMut(PadChange) + Send + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let active = Arc::new(AtomicBool::new(false));
        let (stopped, on) = (stop.clone(), active.clone());
        std::thread::spawn(move || {
            let mut changes = Changes::default();
            let mut looked: Option<Instant> = None;
            while !stopped.load(Ordering::Relaxed) {
                let active = on.load(Ordering::Relaxed);
                let mut now = [None; MAX_PADS];
                if active {
                    let look = looked.is_none_or(|at| at.elapsed() >= LOOK_FOR_NEW);
                    if look {
                        looked = Some(Instant::now());
                    }
                    let own = VIRTUAL_SLOTS.load(Ordering::Relaxed);
                    for (i, pad) in now.iter_mut().enumerate() {
                        if own & (1 << i) == 0 && (look || changes.is_sent(i)) {
                            *pad = read(i as u32);
                        }
                    }
                }
                changes.update(active, &now, &mut on_change);
                std::thread::sleep(if active { POLL } else { IDLE_POLL });
            }
            // Unplugs them on the other PC.
            changes.update(true, &[None; MAX_PADS], &mut on_change);
        });
        Self { stop, active }
    }

    pub fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Relaxed);
    }
}

impl Drop for PadReader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Gamepads of the other PC, visible to games on this one. Dropping it unplugs them.
pub struct VirtualPads {
    changes: flume::Sender<PadChange>,
}

struct Plugged {
    pad: Xbox360Wired<Client>,
    slot: u8,
}

impl Drop for Plugged {
    fn drop(&mut self) {
        let _ = self.pad.unplug();
        VIRTUAL_SLOTS.fetch_and(!self.slot, Ordering::Relaxed);
    }
}

/// Gamepads plugged into this PC, without our own virtual ones.
pub fn plugged_in() -> u8 {
    let own = VIRTUAL_SLOTS.load(Ordering::Relaxed);
    let real = |i: &u32| own & (1 << i) == 0 && read(*i).is_some();
    (0..MAX_PADS as u32).filter(real).count() as u8
}

/// Whether the ViGEmBus driver is installed and running.
pub fn driver_ready() -> bool {
    Client::connect().is_ok()
}

fn plug_in() -> Result<Plugged, Error> {
    let mut pad = Xbox360Wired::new(Client::connect()?, TargetId::XBOX360_WIRED);
    pad.plugin()?;
    pad.wait_ready()?;
    let slot = 1u8.checked_shl(pad.get_user_index()?).unwrap_or(0);
    VIRTUAL_SLOTS.fetch_or(slot, Ordering::Relaxed);
    Ok(Plugged { pad, slot })
}

fn explain(err: Error) -> String {
    match err {
        Error::BusNotFound => "the ViGEmBus driver is not installed on it. Open Yest KVM there and click Install in Settings, next to Receive gamepads".into(),
        err => format!("its ViGEmBus driver reports: {err}"),
    }
}

impl VirtualPads {
    /// `on_error` runs once when a gamepad can't be shown. Nothing is shown after that.
    pub fn start(on_error: impl FnOnce(String) + Send + 'static) -> Self {
        let (changes, rx) = flume::unbounded::<PadChange>();
        std::thread::spawn(move || {
            let mut pads: [Option<Plugged>; MAX_PADS] = Default::default();
            while let Ok((index, state)) = rx.recv() {
                let Some(place) = pads.get_mut(usize::from(index)) else {
                    continue;
                };
                let Some(state) = state else {
                    *place = None;
                    continue;
                };
                let result = match place {
                    Some(plugged) => Ok(plugged),
                    None => plug_in().map(|plugged| place.insert(plugged)),
                }
                .and_then(|plugged| {
                    plugged.pad.update(&XGamepad {
                        buttons: XButtons(state.buttons),
                        left_trigger: state.left_trigger,
                        right_trigger: state.right_trigger,
                        thumb_lx: state.left_stick.0,
                        thumb_ly: state.left_stick.1,
                        thumb_rx: state.right_stick.0,
                        thumb_ry: state.right_stick.1,
                    })
                });
                if let Err(err) = result {
                    on_error(explain(err));
                    return;
                }
            }
        });
        Self { changes }
    }

    /// False when showing gamepads failed before.
    pub fn apply(&self, change: PadChange) -> bool {
        self.changes.send(change).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs the ViGEmBus driver. Presses A on a virtual gamepad and reads it back.
    #[test]
    #[ignore = "needs the ViGEmBus driver"]
    fn a_shown_gamepad_reaches_programs_and_is_not_sent_back() {
        let (failed, errors) = flume::unbounded();
        let pads = VirtualPads::start(move |err| {
            let _ = failed.send(err);
        });
        let pressed = PadState {
            buttons: 0x1000,
            left_stick: (12_000, -5_000),
            ..PadState::default()
        };
        pads.apply((0, Some(pressed)));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !(0..4).any(|i| read(i) == Some(pressed)) {
            assert_eq!(errors.try_recv().ok(), None);
            assert!(Instant::now() < deadline, "no program sees the gamepad");
            std::thread::sleep(Duration::from_millis(20));
        }
        let (tx, rx) = flume::unbounded();
        let reader = PadReader::start(move |change| {
            let _ = tx.send(change);
        });
        reader.set_active(true);
        std::thread::sleep(Duration::from_millis(300));
        assert!(rx.try_iter().all(|(_, state)| state != Some(pressed)));
    }

    #[test]
    fn a_missing_driver_is_explained() {
        assert!(explain(Error::BusNotFound).contains("not installed"));
    }
}
