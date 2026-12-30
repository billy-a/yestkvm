//! Windows input capture backend (`WH_KEYBOARD_LL` + mouse-only Raw Input).
//!
//! Critical Win32 invariants:
//! 1. Dedicated OS thread pumping blocking `GetMessageW` (never `PeekMessageW` busy loop).
//! 2. Zero blocking I/O, mutexes, or allocations inside `WH_KEYBOARD_LL` / `WH_MOUSE_LL`.
//! 3. Raw Input registered ONLY for mouse (`HID_USAGE_GENERIC_MOUSE`), never keyboard.

use crate::logic::{
    HotkeyAction, HotkeyMatcher, OverlayKeyAction, PanicChordDetector, VK_LMENU, VK_LSHIFT,
    VK_MENU, VK_RMENU, VK_RSHIFT, VK_SHIFT, VK_TAB, YESTKVM_INJECT_TAG, classify_overlay_key,
    decode_raw_mouse_buttons,
};
use crate::{CaptureConfig, CaptureError, CapturedInputEvent, InputCapture};
use kvm_core::{Hotkey, LockFreeDeltaCoalescer};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;
use windows::Win32::Foundation::{HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::{
    AVRT_PRIORITY_CRITICAL, AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
    AvSetMmThreadPriority, GetCurrentThread, GetCurrentThreadId, SetThreadPriority,
    THREAD_PRIORITY_HIGHEST,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
    RID_INPUT, RIDEV_INPUTSINK, RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos,
    GetMessageW, GetSystemMetrics, HHOOK, HWND_MESSAGE, KBDLLHOOKSTRUCT, LLKHF_ALTDOWN,
    LLKHF_EXTENDED, LLKHF_INJECTED, LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT, PostThreadMessageW,
    RegisterClassW, SM_MOUSEPRESENT, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx,
    WH_KEYBOARD_LL, WH_MOUSE_LL, WINDOW_EX_STYLE, WM_INPUT, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP, WNDCLASSW, WS_OVERLAPPED,
};
use windows::core::{PCWSTR, w};

static ACTIVE_HOOK_STATE: AtomicPtr<HookState> = AtomicPtr::new(std::ptr::null_mut());

/// When the hooks last saw the mouse or keyboard, in the time of `GetTickCount`.
static LAST_INPUT: AtomicU32 = AtomicU32::new(0);

/// How long nobody has used this PC, or another one with its mouse and keyboard.
pub fn idle_for() -> Duration {
    let mut info = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    let seen = LAST_INPUT.load(Ordering::Relaxed);
    // SAFETY: `info` has its size set, and both calls only read the state of the system.
    let (known, now) = unsafe { (GetLastInputInfo(&raw mut info).as_bool(), GetTickCount()) };
    let by_windows = if known { info.dwTime } else { seen };
    // Windows does not count what the hooks keep from it.
    let idle = now.wrapping_sub(seen).min(now.wrapping_sub(by_windows));
    Duration::from_millis(idle.into())
}

/// How long after the mouse came back a movement may still lead to where the cursor waited.
const JUST_BACK_MS: u32 = 250;

/// Whether a movement that leads to `to` began somewhere else than at `cursor`. Windows works out
/// where it leads before it asks the hook. When the cursor was sent home in between, letting it
/// through would take the cursor back. No hand moves this far from one event to the next.
const fn is_from_elsewhere(to: (i32, i32), cursor: (i32, i32)) -> bool {
    const FAR: u32 = 400;
    to.0.abs_diff(cursor.0) > FAR || to.1.abs_diff(cursor.1) > FAR
}

struct HookState {
    coalescer: Arc<LockFreeDeltaCoalescer>,
    events_tx: flume::Sender<CapturedInputEvent>,
    forwarding_active: Arc<AtomicBool>,
    came_back: Arc<AtomicU32>,
    overlay_active: Arc<AtomicBool>,
    swallow_alt_tab: Arc<AtomicBool>,
    shift_held: AtomicBool,
    alt_held: AtomicBool,
    panic_detector: PanicChordDetector,
    hotkeys: Arc<HotkeyMatcher>,
}

/// Returns `false` when Windows detects no physical mouse attached (cursor may be hidden).
pub fn has_physical_mouse() -> bool {
    // SAFETY: `GetSystemMetrics` is thread-safe and reads OS hardware capability metrics.
    unsafe { GetSystemMetrics(SM_MOUSEPRESENT) != 0 }
}

/// Windows global low-level hook + mouse-only Raw Input capture backend.
pub struct WindowsInputCapture {
    forwarding_active: Arc<AtomicBool>,
    /// Tick count of when the mouse came back from another PC, 0 when it did not yet.
    came_back: Arc<AtomicU32>,
    overlay_active: Arc<AtomicBool>,
    swallow_alt_tab: Arc<AtomicBool>,
    hotkeys: Arc<HotkeyMatcher>,
    thread_id: Arc<AtomicU32>,
    worker: Option<JoinHandle<()>>,
}

impl WindowsInputCapture {
    pub fn new() -> Self {
        Self {
            forwarding_active: Arc::new(AtomicBool::new(false)),
            came_back: Arc::default(),
            overlay_active: Arc::new(AtomicBool::new(false)),
            swallow_alt_tab: Arc::new(AtomicBool::new(true)),
            hotkeys: Arc::new(HotkeyMatcher::default()),
            thread_id: Arc::new(AtomicU32::new(0)),
            worker: None,
        }
    }

    pub const fn swallow_result() -> LRESULT {
        LRESULT(1)
    }
}

impl Default for WindowsInputCapture {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for WindowsInputCapture {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

impl InputCapture for WindowsInputCapture {
    fn start(
        &mut self,
        config: CaptureConfig,
        coalescer: Arc<LockFreeDeltaCoalescer>,
    ) -> Result<flume::Receiver<CapturedInputEvent>, CaptureError> {
        if self.worker.is_some() {
            return Err(CaptureError::AlreadyRunning);
        }

        let (events_tx, events_rx) = flume::unbounded();
        let (init_tx, init_rx) = flume::bounded::<Result<(), String>>(1);

        self.swallow_alt_tab
            .store(config.swallow_alt_tab, Ordering::Release);
        let forwarding_active = Arc::clone(&self.forwarding_active);
        let came_back = Arc::clone(&self.came_back);
        let overlay_active = Arc::clone(&self.overlay_active);
        let swallow_alt_tab = Arc::clone(&self.swallow_alt_tab);
        let hotkeys = Arc::clone(&self.hotkeys);
        let thread_id = Arc::clone(&self.thread_id);

        let handle = std::thread::Builder::new()
            .name("yestkvm-win32-capture".into())
            .spawn(move || {
                run_capture_thread(
                    coalescer,
                    events_tx,
                    forwarding_active,
                    came_back,
                    overlay_active,
                    swallow_alt_tab,
                    hotkeys,
                    thread_id,
                    init_tx,
                );
            })
            .map_err(|e| CaptureError::Backend(format!("spawn Win32 capture thread: {e}")))?;

        match init_rx.recv() {
            Ok(Ok(())) => {
                self.worker = Some(handle);
                Ok(events_rx)
            }
            Ok(Err(msg)) => {
                let _ = handle.join();
                Err(CaptureError::Backend(msg))
            }
            Err(_) => {
                let _ = handle.join();
                Err(CaptureError::Backend(
                    "Win32 capture thread terminated before initialization".into(),
                ))
            }
        }
    }

    fn set_forwarding_active(&mut self, active: bool) {
        if !active && self.forwarding_active.load(Ordering::Acquire) {
            // SAFETY: Reads the clock that input events are stamped with.
            let now = unsafe { GetTickCount() };
            self.came_back.store(now.max(1), Ordering::Release);
        }
        self.forwarding_active.store(active, Ordering::Release);
    }

    fn set_overlay_active(&mut self, active: bool) {
        self.overlay_active.store(active, Ordering::Release);
    }

    fn set_swallow_alt_tab(&mut self, swallow: bool) {
        self.swallow_alt_tab.store(swallow, Ordering::Release);
        if !swallow {
            self.overlay_active.store(false, Ordering::Release);
        }
    }

    fn set_hotkeys(&mut self, switch_pc: Option<Hotkey>, toggle_lock: Option<Hotkey>) {
        self.hotkeys.set(switch_pc, toggle_lock);
    }

    fn stop(&mut self) -> Result<(), CaptureError> {
        let tid = self.thread_id.swap(0, Ordering::AcqRel);
        if tid != 0 {
            // SAFETY: Sends `WM_QUIT` to terminate the blocking `GetMessageW` loop cleanly.
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn run_capture_thread(
    coalescer: Arc<LockFreeDeltaCoalescer>,
    events_tx: flume::Sender<CapturedInputEvent>,
    forwarding_active: Arc<AtomicBool>,
    came_back: Arc<AtomicU32>,
    overlay_active: Arc<AtomicBool>,
    swallow_alt_tab: Arc<AtomicBool>,
    hotkeys: Arc<HotkeyMatcher>,
    thread_id_out: Arc<AtomicU32>,
    init_tx: flume::Sender<Result<(), String>>,
) {
    let state = Box::new(HookState {
        coalescer,
        events_tx,
        forwarding_active,
        came_back,
        overlay_active,
        swallow_alt_tab,
        shift_held: AtomicBool::new(false),
        alt_held: AtomicBool::new(false),
        panic_detector: PanicChordDetector::new(),
        hotkeys,
    });
    let state_ptr = Box::into_raw(state);
    if ACTIVE_HOOK_STATE
        .compare_exchange(
            std::ptr::null_mut(),
            state_ptr,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_err()
    {
        // SAFETY: `state_ptr` was just allocated by `Box::into_raw` and never published.
        unsafe { drop(Box::from_raw(state_ptr)) };
        let _ = init_tx.send(Err(
            "another WindowsInputCapture instance is already active".into(),
        ));
        return;
    }

    let result = run_win32_loop(&thread_id_out, &init_tx);

    // Clear global pointer ONLY AFTER hooks are unhooked inside `run_win32_loop`.
    ACTIVE_HOOK_STATE.store(std::ptr::null_mut(), Ordering::Release);
    // SAFETY: Hooks are unhooked and `ACTIVE_HOOK_STATE` is null; no callback can access `state_ptr`.
    unsafe { drop(Box::from_raw(state_ptr)) };
    thread_id_out.store(0, Ordering::Release);

    if let Err(err) = result {
        let _ = init_tx.send(Err(err));
    }
}

fn run_win32_loop(
    thread_id_out: &AtomicU32,
    init_tx: &flume::Sender<Result<(), String>>,
) -> Result<(), String> {
    // SAFETY: Current module handle for registering hidden message-only window and hooks.
    let hmod = unsafe { GetModuleHandleW(PCWSTR::null()) }
        .map_err(|e| format!("GetModuleHandleW failed: {e}"))?;
    let hinstance = HINSTANCE(hmod.0);

    let class_name = w!("yestkvm_rawinput_sink");
    let wc = WNDCLASSW {
        lpfnWndProc: Some(message_wnd_proc),
        hInstance: hinstance,
        lpszClassName: class_name,
        ..Default::default()
    };
    // SAFETY: `wc` contains valid static strings and function pointer.
    unsafe { RegisterClassW(&wc) };

    // SAFETY: Creates hidden `HWND_MESSAGE` sink window (non-activating, no taskbar entry).
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!("yestkvm-input-sink"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinstance),
            None,
        )
    }
    .map_err(|e| format!("CreateWindowExW(HWND_MESSAGE) failed: {e}"))?;

    struct WindowGuard(HWND);
    impl Drop for WindowGuard {
        fn drop(&mut self) {
            // SAFETY: Destroy sink window created on this thread before exit.
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }
    let _wnd_guard = WindowGuard(hwnd);

    // Register Raw Input strictly for MOUSE ONLY (never keyboard) to avoid WH_KEYBOARD_LL bypass.
    let rid = [RAWINPUTDEVICE {
        usUsagePage: 0x01,
        usUsage: 0x02,
        dwFlags: RIDEV_INPUTSINK,
        hwndTarget: hwnd,
    }];
    // SAFETY: Valid single-element `RAWINPUTDEVICE` slice for HID mouse.
    unsafe { RegisterRawInputDevices(&rid, std::mem::size_of::<RAWINPUTDEVICE>() as u32) }
        .map_err(|e| format!("RegisterRawInputDevices (mouse) failed: {e}"))?;

    // SAFETY: Low-level hooks installed on dedicated `GetMessageW` thread.
    let kb_hook =
        unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook_proc), Some(hinstance), 0) }
            .map_err(|e| format!("SetWindowsHookExW(WH_KEYBOARD_LL) failed: {e}"))?;
    let mouse_hook =
        unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), Some(hinstance), 0) }
            .map_err(|e| {
                // SAFETY: `kb_hook` was just created above and must be unhooked on failure.
                unsafe {
                    let _ = UnhookWindowsHookEx(kb_hook);
                }
                format!("SetWindowsHookExW(WH_MOUSE_LL) failed: {e}")
            })?;

    struct HookGuard(HHOOK, HHOOK);
    impl Drop for HookGuard {
        fn drop(&mut self) {
            // SAFETY: Unhook both global hooks on the thread that installed them.
            unsafe {
                let _ = UnhookWindowsHookEx(self.0);
                let _ = UnhookWindowsHookEx(self.1);
            }
        }
    }
    let _hook_guard = HookGuard(kb_hook, mouse_hook);

    // SAFETY: Reads OS thread ID for `PostThreadMessageW(WM_QUIT)`.
    let tid = unsafe { GetCurrentThreadId() };
    thread_id_out.store(tid, Ordering::Release);
    // Elevate hook thread and register with Windows MMCSS (`Games` / Critical) so scheduler
    // delivers raw input and keyboard hooks with minimum possible OS wakeup jitter.
    struct MmcssGuard(Option<HANDLE>);
    impl Drop for MmcssGuard {
        fn drop(&mut self) {
            if let Some(handle) = self.0.take() {
                // SAFETY: `handle` was returned by `AvSetMmThreadCharacteristicsW`.
                unsafe {
                    let _ = AvRevertMmThreadCharacteristics(handle);
                }
            }
        }
    }
    // SAFETY: `GetCurrentThread` is valid for this dedicated hook thread; MMCSS registration is RAII-guarded.
    let _mmcss_guard = unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
        let mut task_idx = 0u32;
        if let Ok(avrt) = AvSetMmThreadCharacteristicsW(w!("Games"), &mut task_idx) {
            let _ = AvSetMmThreadPriority(avrt, AVRT_PRIORITY_CRITICAL);
            MmcssGuard(Some(avrt))
        } else {
            MmcssGuard(None)
        }
    };
    let _ = init_tx.send(Ok(()));

    let mut msg = MSG::default();
    loop {
        // SAFETY: Blocking `GetMessageW` avoids CPU spin loops.
        let status = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if status.0 <= 0 {
            break;
        }
        // SAFETY: Dispatches `WM_INPUT` to `message_wnd_proc`.
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    Ok(())
}

unsafe extern "system" fn keyboard_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        // SAFETY: Win32 contract requires forwarding negative hook codes.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    let state_ptr = ACTIVE_HOOK_STATE.load(Ordering::Acquire);
    if state_ptr.is_null() {
        // SAFETY: Fallback pass-through when state is cleared.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    // SAFETY: `lparam` points to `KBDLLHOOKSTRUCT`; `state_ptr` lives until after `UnhookWindowsHookEx`.
    let (kb, state) = unsafe { (&*(lparam.0 as *const KBDLLHOOKSTRUCT), &*state_ptr) };

    if (kb.flags.0 & LLKHF_INJECTED.0) != 0 || kb.dwExtraInfo == YESTKVM_INJECT_TAG {
        // SAFETY: Never capture our own synthetic `SendInput` events.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    LAST_INPUT.store(kb.time, Ordering::Relaxed);
    let msg_id = wparam.0 as u32;
    let pressed = matches!(msg_id, WM_KEYDOWN | WM_SYSKEYDOWN);
    let released = matches!(msg_id, WM_KEYUP | WM_SYSKEYUP);

    if (pressed || released) && matches!(kb.vkCode, VK_SHIFT | VK_LSHIFT | VK_RSHIFT) {
        state.shift_held.store(pressed, Ordering::Relaxed);
    }
    if (pressed || released) && matches!(kb.vkCode, VK_MENU | VK_LMENU | VK_RMENU) {
        state.alt_held.store(pressed, Ordering::Relaxed);
    }

    if pressed || released {
        state.hotkeys.track(kb.vkCode, pressed);
    }

    if (pressed || released)
        && state
            .panic_detector
            .on_key(kb.vkCode, pressed, u64::from(kb.time))
    {
        state.forwarding_active.store(false, Ordering::Release);
        state.overlay_active.store(false, Ordering::Release);
        let _ = state.events_tx.try_send(CapturedInputEvent::PanicReclaim);
        // SAFETY: Forward panic key release/state cleanly to local OS.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    if state.overlay_active.load(Ordering::Acquire) && (pressed || released) {
        let shift_held = state.shift_held.load(Ordering::Relaxed);
        if let OverlayKeyAction::Emit(ev) = classify_overlay_key(kb.vkCode, pressed, shift_held) {
            if matches!(
                ev,
                CapturedInputEvent::OverlayCommit | CapturedInputEvent::OverlayCancel
            ) {
                state.overlay_active.store(false, Ordering::Release);
            }
            let _ = state.events_tx.try_send(ev);
        }
        if !pressed && matches!(kb.vkCode, VK_MENU | VK_LMENU | VK_RMENU) {
            // Always forward physical Alt key-up so Windows never gets stuck thinking Alt is held.
            // SAFETY: Passing key-up through restores clean local modifier state.
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        }
        return WindowsInputCapture::swallow_result();
    }

    if (pressed || released)
        && let Some(action) = state.hotkeys.on_key(kb.vkCode, pressed)
    {
        if let HotkeyAction::Emit(ev) = action {
            let _ = state.events_tx.try_send(ev);
        }
        return WindowsInputCapture::swallow_result();
    }

    if state.swallow_alt_tab.load(Ordering::Acquire)
        && pressed
        && kb.vkCode == VK_TAB
        && ((kb.flags.0 & LLKHF_ALTDOWN.0) != 0 || state.alt_held.load(Ordering::Relaxed))
        && state
            .events_tx
            .try_send(CapturedInputEvent::OverlayTrigger)
            .is_ok()
    {
        state.overlay_active.store(true, Ordering::Release);
        return WindowsInputCapture::swallow_result();
    }

    if state.forwarding_active.load(Ordering::Acquire) && (pressed || released) {
        let scan_code = kb.scanCode
            | if (kb.flags.0 & LLKHF_EXTENDED.0) != 0 {
                0xE000
            } else {
                0
            };
        let _ = state.events_tx.try_send(CapturedInputEvent::Key {
            scan_code,
            virtual_key: kb.vkCode,
            pressed,
        });
        return WindowsInputCapture::swallow_result();
    }

    // SAFETY: Default pass-through to Windows hook chain.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn mouse_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        // SAFETY: Win32 contract requires forwarding negative hook codes.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    let state_ptr = ACTIVE_HOOK_STATE.load(Ordering::Acquire);
    if state_ptr.is_null() {
        // SAFETY: Pass-through when state is cleared.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    // SAFETY: `lparam` points to `MSLLHOOKSTRUCT`; `state_ptr` lives until after `UnhookWindowsHookEx`.
    let (ms, state) = unsafe { (&*(lparam.0 as *const MSLLHOOKSTRUCT), &*state_ptr) };

    if (ms.flags & LLMHF_INJECTED) != 0 || ms.dwExtraInfo == YESTKVM_INJECT_TAG {
        // SAFETY: Pass through synthetic cursor moves/clicks.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    LAST_INPUT.store(ms.time, Ordering::Relaxed);
    if state.forwarding_active.load(Ordering::Acquire) {
        // Suppress local cursor movement/clicks while Raw Input (`WM_INPUT`) delivers 8000Hz deltas.
        return WindowsInputCapture::swallow_result();
    }

    let came_back = state.came_back.load(Ordering::Acquire);
    if came_back != 0 && wparam.0 as u32 == WM_MOUSEMOVE {
        // SAFETY: Reads the clock that input events are stamped with.
        let ago = unsafe { GetTickCount() }.wrapping_sub(came_back);
        let mut cursor = POINT::default();
        // SAFETY: Writes the place of the cursor to `cursor`.
        let known = ago < JUST_BACK_MS && unsafe { GetCursorPos(&raw mut cursor) }.is_ok();
        if known && is_from_elsewhere((ms.pt.x, ms.pt.y), (cursor.x, cursor.y)) {
            return WindowsInputCapture::swallow_result();
        }
    }

    // A window dragged back from the peer follows the cursor until the button goes up here.
    if wparam.0 as u32 == WM_LBUTTONUP {
        let _ = state.events_tx.try_send(CapturedInputEvent::MouseButton {
            button: 1,
            pressed: false,
        });
    }

    // SAFETY: Default pass-through when controlling local PC.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn message_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_INPUT {
        let state_ptr = ACTIVE_HOOK_STATE.load(Ordering::Acquire);
        if !state_ptr.is_null() {
            // SAFETY: `state_ptr` remains valid while the message loop runs on this thread.
            let state = unsafe { &*state_ptr };
            if state.forwarding_active.load(Ordering::Acquire) {
                let mut buf = [0u8; std::mem::size_of::<RAWINPUT>()];
                let mut size = buf.len() as u32;
                // SAFETY: Stack-allocated `RAWINPUT` buffer prevents heap allocations in `WM_INPUT`.
                let read = unsafe {
                    GetRawInputData(
                        HRAWINPUT(lparam.0 as *mut core::ffi::c_void),
                        RID_INPUT,
                        Some(buf.as_mut_ptr().cast()),
                        &mut size,
                        std::mem::size_of::<RAWINPUTHEADER>() as u32,
                    )
                };
                if read != u32::MAX && (read as usize) >= std::mem::size_of::<RAWINPUT>() {
                    // SAFETY: `buf` is at least `size_of::<RAWINPUT>()`; `read_unaligned` handles alignment safely.
                    let raw = unsafe { std::ptr::read_unaligned(buf.as_ptr().cast::<RAWINPUT>()) };
                    if raw.header.dwType == RIM_TYPEMOUSE.0 {
                        // SAFETY: `raw.data.mouse` is active when `dwType == RIM_TYPEMOUSE`.
                        let mouse = unsafe { raw.data.mouse };
                        if mouse.ulExtraInformation == (YESTKVM_INJECT_TAG as u32) {
                            return LRESULT(0);
                        }
                        if (mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0) == 0
                            && (mouse.lLastX != 0 || mouse.lLastY != 0)
                        {
                            state.coalescer.push_delta(mouse.lLastX, mouse.lLastY);
                        }
                        // SAFETY: Anonymous union fields are `Copy` integers inside `RAWMOUSE`.
                        let (btn_flags, btn_data) = unsafe {
                            (
                                mouse.Anonymous.Anonymous.usButtonFlags,
                                mouse.Anonymous.Anonymous.usButtonData,
                            )
                        };
                        if btn_flags != 0 {
                            for ev in decode_raw_mouse_buttons(btn_flags, btn_data) {
                                let _ = state.events_tx.try_send(ev);
                            }
                        }
                    }
                }
            }
        }
        return LRESULT(0);
    }

    // SAFETY: Standard default window procedure for non-`WM_INPUT` messages.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::is_from_elsewhere;

    #[test]
    fn a_movement_from_before_the_cursor_came_home_is_told_apart() {
        // Sent home to the left edge, while a movement began where the cursor waited.
        assert!(is_from_elsewhere((1925, 806), (6, 490)));
        assert!(
            is_from_elsewhere((1300, 900), (1280, 6)),
            "above each other"
        );
        // A quick hand with a slow mouse, also past the edge of the screen.
        assert!(!is_from_elsewhere((260, 610), (6, 490)));
        assert!(!is_from_elsewhere((-210, 400), (6, 490)));
        // Not sent home yet.
        assert!(!is_from_elsewhere((1925, 806), (1919, 810)));
    }
}
