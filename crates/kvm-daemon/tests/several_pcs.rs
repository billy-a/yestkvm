//! Three simulated PCs in a row, B - A - C, over real encrypted loopback sessions.

use kvm_core::{
    DpiScale, LockFreeDeltaCoalescer, ModifierKey, MonitorLink, MonitorRect, NetworkQuality,
    PeerId, ScreenEdge,
};
use kvm_daemon::{ClipboardPayload, ClipboardProvider, MockClipboardProvider, SessionCoordinator};
use kvm_discovery::{DeviceIdentity, InMemorySecretStore};
use kvm_input_capture::hub::InputHub;
use kvm_input_capture::{CaptureConfig, CaptureError, CapturedInputEvent, InputCapture};
use kvm_input_emulation::{EmulatedInputEvent, EmulationError, InputEmulation};
use kvm_proto::{Decision, HybridConfig, HybridListener, HybridSession, PeerAuthPolicy};
use kvm_window_mgr::WindowManager;
use kvm_window_mgr::mock::MockWindowManager;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::{JoinHandle, LocalSet};

const WIDTH: i32 = 1920;
const HEIGHT: i32 = 1080;
const KEY_A: u32 = 65;

/// The screen, mouse and clipboard of one simulated PC.
#[derive(Default)]
struct Desk {
    cursor: Mutex<(i32, i32)>,
    keys: Mutex<Vec<(u32, bool)>>,
    clipboard: MockClipboardProvider,
    captured: AtomicBool,
    hook: Mutex<Option<flume::Sender<CapturedInputEvent>>>,
}

impl Desk {
    fn cursor(&self) -> (i32, i32) {
        *self.cursor.lock().unwrap()
    }

    fn move_by(&self, dx: i32, dy: i32) {
        let mut at = self.cursor.lock().unwrap();
        *at = (
            (at.0 + dx).clamp(0, WIDTH - 1),
            (at.1 + dy).clamp(0, HEIGHT - 1),
        );
    }
}

struct Hook(Arc<Desk>);

impl InputCapture for Hook {
    fn start(
        &mut self,
        _: CaptureConfig,
        _: Arc<LockFreeDeltaCoalescer>,
    ) -> Result<flume::Receiver<CapturedInputEvent>, CaptureError> {
        let (tx, rx) = flume::unbounded();
        *self.0.hook.lock().unwrap() = Some(tx);
        Ok(rx)
    }

    fn set_forwarding_active(&mut self, active: bool) {
        self.0.captured.store(active, Ordering::Release);
    }

    fn stop(&mut self) -> Result<(), CaptureError> {
        *self.0.hook.lock().unwrap() = None;
        Ok(())
    }
}

struct Emulation(Arc<Desk>);

impl InputEmulation for Emulation {
    fn emit(&mut self, event: EmulatedInputEvent) -> Result<(), EmulationError> {
        match event {
            EmulatedInputEvent::MouseMoveAbs { x, y } => *self.0.cursor.lock().unwrap() = (x, y),
            EmulatedInputEvent::MouseMoveDelta { dx, dy } => self.0.move_by(dx, dy),
            EmulatedInputEvent::Key {
                virtual_key,
                pressed,
                ..
            } => self.0.keys.lock().unwrap().push((virtual_key, pressed)),
            _ => {}
        }
        Ok(())
    }

    fn release_modifiers(&mut self, held: &[ModifierKey]) -> Result<(), EmulationError> {
        let mut keys = self.0.keys.lock().unwrap();
        keys.extend(held.iter().map(|_| (0, false)));
        Ok(())
    }
}

struct Clipboard(Arc<Desk>);

impl ClipboardProvider for Clipboard {
    fn sequence_number(&self) -> u64 {
        self.0.clipboard.sequence_number()
    }

    fn read(&self) -> Result<Option<ClipboardPayload>, String> {
        self.0.clipboard.read()
    }

    fn write(&self, payload: &ClipboardPayload) -> Result<(), String> {
        self.0.clipboard.write(payload)
    }
}

struct Windows(Arc<Desk>, MockWindowManager);

impl WindowManager for Windows {
    fn list_windows(&self) -> Result<Vec<kvm_core::WindowInfo>, kvm_window_mgr::WindowMgrError> {
        self.1.list_windows()
    }

    fn extract_icon(
        &self,
        window: kvm_core::WindowId,
    ) -> Result<Option<kvm_window_mgr::IconBitmap>, kvm_window_mgr::WindowMgrError> {
        self.1.extract_icon(window)
    }

    fn focus_window(
        &self,
        window: kvm_core::WindowId,
    ) -> Result<kvm_window_mgr::FocusResult, kvm_window_mgr::WindowMgrError> {
        self.1.focus_window(window)
    }

    fn cursor_pos(&self) -> Option<(i32, i32)> {
        Some(self.0.cursor())
    }
}

struct Pc {
    desk: Arc<Desk>,
    hub: InputHub,
    identity: DeviceIdentity,
}

impl Pc {
    fn new() -> Self {
        let desk = Arc::new(Desk::default());
        *desk.cursor.lock().unwrap() = (WIDTH / 2, HEIGHT / 2);
        let hook = desk.clone();
        Self {
            desk,
            hub: InputHub::new(move || Box::new(Hook(hook.clone()))),
            identity: DeviceIdentity::load_or_create(&mut InMemorySecretStore::new()).unwrap(),
        }
    }

    /// The user of this PC moves its mouse, in steps a real one would make.
    async fn mouse(&self, dx: i32, dy: i32) {
        for _ in 0..40 {
            if self.desk.captured.load(Ordering::Acquire) {
                self.event(CapturedInputEvent::MouseDelta {
                    dx: dx / 40,
                    dy: dy / 40,
                });
            } else {
                self.desk.move_by(dx / 40, dy / 40);
            }
            tokio::time::sleep(Duration::from_millis(8)).await;
        }
    }

    fn event(&self, event: CapturedInputEvent) {
        let hook = self.desk.hook.lock().unwrap();
        hook.as_ref().expect("hook").send(event).unwrap();
    }

    /// Types on this PC and says on which of `pcs` it arrived.
    async fn type_on(&self, pcs: [&Self; 3]) -> Vec<usize> {
        if self.desk.captured.load(Ordering::Acquire) {
            for pressed in [true, false] {
                self.event(CapturedInputEvent::Key {
                    scan_code: 30,
                    virtual_key: KEY_A,
                    pressed,
                });
            }
        } else {
            let mut keys = self.desk.keys.lock().unwrap();
            keys.extend([(KEY_A, true), (KEY_A, false)]);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        let took = |pc: &Self| {
            let keys = std::mem::take(&mut *pc.desk.keys.lock().unwrap());
            keys.contains(&(KEY_A, true)) && keys.contains(&(KEY_A, false))
        };
        (0..3).filter(|i| took(pcs[*i])).collect()
    }

    fn coordinator(&self, session: HybridSession) -> SessionCoordinator {
        SessionCoordinator::start_full(
            Arc::new(session),
            self.identity.peer_id(),
            Box::new(self.hub.seat()),
            Box::new(Emulation(self.desk.clone())),
            Box::new(Windows(self.desk.clone(), MockWindowManager::default())),
            Box::new(Clipboard(self.desk.clone())),
            None,
            NetworkQuality::Ethernet,
            false,
            true,
        )
        .unwrap()
    }
}

fn screen(peer: PeerId) -> MonitorRect {
    MonitorRect {
        id: format!("screen-{}", peer.short_hex()),
        x: 0,
        y: 0,
        width: WIDTH,
        height: HEIGHT,
        dpi_scale: DpiScale::STANDARD,
    }
}

/// Does what the session loop of the app does for one connection.
fn run(mut coordinator: SessionCoordinator, desk: Arc<Desk>) -> JoinHandle<()> {
    tokio::task::spawn_local(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(4));
        loop {
            tokio::select! {
                step = coordinator.step() => {
                    if !matches!(step, Ok(None)) {
                        return;
                    }
                }
                _ = tick.tick() => {
                    let (x, y) = desk.cursor();
                    if !coordinator.is_forwarding_active() {
                        coordinator.process_local_cursor_pos(x, y);
                    }
                    coordinator.sync_clipboard_now().unwrap();
                }
            }
        }
    })
}

/// Connects two PCs, `right` being at the right side of `left`.
async fn link(left: &Pc, right: &Pc) -> [JoinHandle<()>; 2] {
    let any = |port| SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let allow = PeerAuthPolicy::TofuPairing(Arc::new(|_, _| Decision::Allow));
    let config = HybridConfig::default();
    let listener =
        HybridListener::bind(any(0), any(0), right.identity.keypair.clone(), "R", config)
            .await
            .unwrap();
    let address = listener.local_tcp_addr().unwrap();
    let key = &left.identity.keypair;
    let (dialed, accepted) = tokio::join!(
        HybridSession::connect_pairing(address, any(0), key, "L", allow.clone(), config),
        listener.accept(allow),
    );
    let (l, r) = (left.identity.peer_id(), right.identity.peer_id());
    let mut coordinators = [
        left.coordinator(dialed.unwrap()),
        right.coordinator(accepted.unwrap()),
    ];
    for coordinator in &mut coordinators {
        for peer in [l, r] {
            coordinator
                .topology_mut()
                .set_peer_monitors(peer, vec![screen(peer)]);
        }
    }
    coordinators[0].set_monitor_link_and_sync(MonitorLink {
        source_peer: l,
        source_monitor_id: screen(l).id,
        source_edge: ScreenEdge::Right,
        target_peer: r,
        target_monitor_id: screen(r).id,
    });
    let [a, b] = coordinators;
    [run(a, left.desk.clone()), run(b, right.desk.clone())]
}

/// Runs a test with B at the left of A and C at its right. Gets the link between A and C.
async fn row(test: impl AsyncFnOnce([&Pc; 3], [JoinHandle<()>; 2])) {
    let pcs = [Pc::new(), Pc::new(), Pc::new()];
    let [b, a, c] = &pcs;
    LocalSet::new()
        .run_until(async {
            let _b_a = link(b, a).await;
            let a_c = link(a, c).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            test([b, a, c], a_c).await;
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_middle_pc_reaches_both_neighbours() {
    row(async |pcs, _| {
        let [b, a, c] = pcs;
        assert_eq!(a.type_on(pcs).await, [1]);
        a.mouse(1200, 0).await;
        assert_eq!(a.type_on(pcs).await, [2], "over the right edge");
        let (x, _) = c.desk.cursor();
        assert!(x > 0 && x < WIDTH / 2, "came in at the left side: {x}");
        a.mouse(-800, 0).await;
        assert_eq!(a.type_on(pcs).await, [1], "back again");
        a.mouse(-1800, 0).await;
        assert_eq!(a.type_on(pcs).await, [0], "over the left edge");
        let (x, _) = b.desk.cursor();
        assert!(x > WIDTH / 2, "came in at the right side: {x}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mouse_goes_through_the_middle_pc_and_back() {
    row(async |pcs, _| {
        let [b, a, c] = pcs;
        b.mouse(1200, 0).await;
        assert_eq!(b.type_on(pcs).await, [1]);
        b.mouse(2400, 0).await;
        assert_eq!(b.type_on(pcs).await, [2], "through A");
        assert_eq!(
            a.type_on(pcs).await,
            [2],
            "A's own keyboard follows its cursor"
        );
        b.mouse(-800, 0).await;
        assert_eq!(b.type_on(pcs).await, [1], "back on A");
        b.mouse(-2400, 0).await;
        assert_eq!(b.type_on(pcs).await, [0], "back home");
        assert!(!a.desk.captured.load(Ordering::Acquire));
        assert!(!c.desk.captured.load(Ordering::Acquire));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn taking_the_mouse_home_ends_the_way_through_the_middle_pc() {
    row(async |pcs, _| {
        let [b, a, _] = pcs;
        b.mouse(1200, 0).await;
        b.mouse(2400, 0).await;
        b.event(CapturedInputEvent::PanicReclaim);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(b.type_on(pcs).await, [0]);
        assert_eq!(a.type_on(pcs).await, [1], "A has its keyboard back too");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_switch_shortcut_visits_every_pc_and_puts_the_cursor_back() {
    row(async |pcs, _| {
        let [_, a, _] = pcs;
        a.desk.move_by(-300, 40);
        let home = a.desk.cursor();
        for expected in [0, 2, 1] {
            a.event(CapturedInputEvent::SwitchPc);
            tokio::time::sleep(Duration::from_millis(200)).await;
            // Letting go of the shortcut's own keys.
            a.desk.keys.lock().unwrap().clear();
            assert_eq!(a.type_on(pcs).await, [expected]);
        }
        assert_eq!(a.desk.cursor(), home);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn one_pc_dropping_out_leaves_the_other_connected() {
    row(async |pcs, a_c| {
        let [_, a, _] = pcs;
        a.mouse(1200, 0).await;
        assert_eq!(a.type_on(pcs).await, [2]);
        // The connection to C ends while the mouse is there.
        for side in a_c {
            side.abort();
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(a.type_on(pcs).await, [1], "the keyboard works here again");
        // Out of the corner where the cursor waited.
        a.mouse(0, -400).await;
        a.mouse(-4000, 0).await;
        assert_eq!(a.type_on(pcs).await, [0], "B is still there");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn copied_text_reaches_every_pc() {
    row(async |pcs, _| {
        let text = |s: &str| ClipboardPayload::Text(s.into());
        for (from, words) in pcs.iter().zip(["from B", "from A", "from C"]) {
            from.desk.clipboard.set_local(Some(text(words)));
            tokio::time::sleep(Duration::from_millis(400)).await;
            for pc in pcs {
                assert_eq!(pc.desk.clipboard.read().unwrap(), Some(text(words)));
            }
        }
        // Nothing keeps going round.
        let count = || pcs.map(|pc| pc.desk.clipboard.sequence_number());
        let before = count();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(count(), before);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_ring_of_pcs_lets_the_mouse_go_all_the_way_round() {
    row(async |pcs, _| {
        let [b, a, c] = pcs;
        let _c_b = link(c, b).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        a.mouse(1200, 0).await;
        assert_eq!(a.type_on(pcs).await, [2]);
        a.mouse(2000, 0).await;
        assert_eq!(a.type_on(pcs).await, [0], "from C to B");
        a.mouse(2000, 0).await;
        assert_eq!(a.type_on(pcs).await, [1], "from B home to A");
        assert!(
            pcs.iter()
                .all(|pc| !pc.desk.captured.load(Ordering::Acquire))
        );
        let (x, _) = a.desk.cursor();
        assert!(x < WIDTH - 20, "not left in the corner: {x}");
        a.mouse(200, 0).await;
        assert!(a.desk.cursor().0 > x, "the mouse moves its own cursor");
    })
    .await;
}
