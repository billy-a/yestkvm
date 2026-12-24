//! Dragging files from one PC to the other.
//!
//! Windows runs a drag inside the app it started in, so it can't leave that PC. Instead the drag
//! ends here and a new one starts there:
//!
//! 1. When something is dragged against the linked edge, [`FileDrag::catch`] puts an almost
//!    invisible window under the cursor. If files are being dragged, Windows offers them to it.
//! 2. Releasing the button drops them on that window. Only their list goes to the other PC.
//! 3. There [`FileDrag::start`] puts the same kind of window under the cursor, and pressing the
//!    button on it starts a drag that carries the files as virtual files. The user still holds
//!    the real button, and letting go drops them on whatever is under the cursor.
//!
//! The coordinator presses and releases the button, in answer to [`FileDragEvent`]s.

use crate::clipboard_files::FileManifest;
use std::path::PathBuf;

/// What happened to a drag, reported to the session loop.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FileDragEvent {
    /// Files are being dragged over the catch window. Release the button to take them.
    Caught,
    /// The files were dropped on the catch window.
    Taken(Vec<PathBuf>),
    /// The start window is under the cursor. Press the button to start the drag.
    Ready,
    /// The drag that was started here is over.
    Finished,
}

/// Drag and drop of this PC, behind a trait so the session logic can be tested without it.
pub trait FileDragPort: Send + Sync {
    /// Looks for a file drag at this cursor position, for a moment.
    fn catch(&self, x: i32, y: i32);
    /// Gets ready to drag `manifest` from the cursor.
    fn start(&self, manifest: FileManifest);
    /// Ends the drag started here without dropping the files.
    fn cancel(&self);
}

#[cfg(target_os = "windows")]
pub use windows_backend::FileDrag;

#[cfg(target_os = "windows")]
mod windows_backend {
    use super::{FileDragEvent, FileDragPort};
    use crate::clipboard_files::{FileFetcher, FileManifest};
    use crate::clipboard_virtual::virtual_files;
    use std::cell::RefCell;
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::JoinHandle;
    use windows::Win32::Foundation::{
        COLORREF, DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, HINSTANCE,
        HWND, LPARAM, LRESULT, POINT, POINTL, S_OK, WPARAM,
    };
    use windows::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, IDataObject, TYMED_HGLOBAL};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Ole::{
        DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, DoDragDrop, IDropSource, IDropSource_Impl,
        IDropTarget, IDropTarget_Impl, OleInitialize, OleUninitialize, RegisterDragDrop,
        ReleaseStgMedium, RevokeDragDrop,
    };
    use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos,
        GetMessageW, HWND_TOPMOST, KillTimer, LWA_ALPHA, MA_NOACTIVATE, MSG, PostMessageW,
        PostQuitMessage, RegisterClassW, SW_HIDE, SWP_NOACTIVATE, SWP_SHOWWINDOW,
        SetLayeredWindowAttributes, SetTimer, SetWindowPos, ShowWindow, TranslateMessage, WM_APP,
        WM_CLOSE, WM_LBUTTONDOWN, WM_MOUSEACTIVATE, WM_TIMER, WNDCLASSW, WS_EX_LAYERED,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    };
    use windows::core::{BOOL, HRESULT, PCWSTR, Ref, implement, w};

    const CF_HDROP: u16 = 15;
    const WM_APP_COMMAND: u32 = WM_APP + 1;
    const HIDE_TIMER: usize = 1;
    /// Windows asks the window under the cursor every few milliseconds during a drag.
    const CATCH_MS: u32 = 200;
    const START_MS: u32 = 1000;
    /// Large enough that the cursor is still on the window a few milliseconds after it opened.
    const HALF_SIZE: i32 = 100;

    enum Command {
        Catch(i32, i32),
        Start(FileManifest),
    }

    /// Owner of the OLE thread that takes and starts file drags.
    pub struct FileDrag {
        commands: flume::Sender<Command>,
        events: flume::Receiver<FileDragEvent>,
        cancelled: Arc<AtomicBool>,
        window: isize,
        worker: Option<JoinHandle<()>>,
    }

    impl FileDrag {
        pub fn new(fetcher: Arc<FileFetcher>) -> Option<Self> {
            let (commands, command_rx) = flume::unbounded();
            let (event_tx, events) = flume::unbounded();
            let (init_tx, init_rx) = flume::bounded(1);
            let cancelled = Arc::new(AtomicBool::new(false));
            let state = State {
                commands: command_rx,
                events: event_tx,
                cancelled: Arc::clone(&cancelled),
                fetcher,
            };
            let worker = std::thread::Builder::new()
                .name("yestkvm-file-drag".into())
                .spawn(move || run(state, &init_tx))
                .ok()?;
            let window = init_rx.recv().unwrap_or(0);
            if window == 0 {
                let _ = worker.join();
                return None;
            }
            Some(Self {
                commands,
                events,
                cancelled,
                window,
                worker: Some(worker),
            })
        }

        pub fn events(&self) -> &flume::Receiver<FileDragEvent> {
            &self.events
        }

        fn post(&self, msg: u32) {
            // SAFETY: Posts to our own window; harmless if it is already gone.
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(self.window as *mut core::ffi::c_void)),
                    msg,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }

        fn send(&self, command: Command) {
            if self.commands.send(command).is_ok() {
                self.post(WM_APP_COMMAND);
            }
        }
    }

    impl FileDragPort for FileDrag {
        fn catch(&self, x: i32, y: i32) {
            self.send(Command::Catch(x, y));
        }

        fn start(&self, manifest: FileManifest) {
            self.cancelled.store(false, Ordering::Release);
            self.send(Command::Start(manifest));
        }

        fn cancel(&self) {
            self.cancelled.store(true, Ordering::Release);
            // Hides the window in case the button never went down on it.
            self.post(WM_TIMER);
        }
    }

    impl Drop for FileDrag {
        fn drop(&mut self) {
            self.cancel();
            self.post(WM_CLOSE);
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }

    struct State {
        commands: flume::Receiver<Command>,
        events: flume::Sender<FileDragEvent>,
        cancelled: Arc<AtomicBool>,
        fetcher: Arc<FileFetcher>,
    }

    thread_local! {
        static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
        /// Files to drag as soon as the button goes down on the window.
        static TO_START: RefCell<Option<IDataObject>> = const { RefCell::new(None) };
    }

    fn with_state<T>(f: impl FnOnce(&mut State) -> T) -> Option<T> {
        STATE.with(|s| s.try_borrow_mut().ok()?.as_mut().map(f))
    }

    fn report(event: FileDragEvent) {
        let _ = with_state(|s| s.events.send(event));
    }

    fn run(state: State, init: &flume::Sender<isize>) {
        // SAFETY: OLE setup for this thread, paired with `OleUninitialize` below.
        if unsafe { OleInitialize(None) }.is_err() {
            let _ = init.send(0);
            return;
        }
        STATE.set(Some(state));
        match create_window() {
            Ok(window) => {
                let target: IDropTarget = CatchTarget.into();
                // SAFETY: Registers our own window on its own thread.
                let registered = unsafe { RegisterDragDrop(window, &target) };
                if let Err(err) = &registered {
                    tracing::warn!(%err, "files can't be dragged to the other PC");
                }
                let _ = init.send(window.0 as isize);
                let mut msg = MSG::default();
                // SAFETY: Message loop of this thread, for the window and for COM calls.
                unsafe {
                    while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    if registered.is_ok() {
                        let _ = RevokeDragDrop(window);
                    }
                    let _ = DestroyWindow(window);
                }
            }
            Err(err) => {
                tracing::warn!(%err, "the file drag window did not open");
                let _ = init.send(0);
            }
        }
        STATE.set(None);
        TO_START.set(None);
        // SAFETY: Paired with the successful `OleInitialize` above.
        unsafe { OleUninitialize() };
    }

    fn create_window() -> windows::core::Result<HWND> {
        // SAFETY: Registers a class with static strings and creates a hidden window of it.
        unsafe {
            let instance = HINSTANCE(GetModuleHandleW(PCWSTR::null())?.0);
            let class = w!("yestkvm_file_drag");
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(wnd_proc),
                hInstance: instance,
                lpszClassName: class,
                ..Default::default()
            });
            let window = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                class,
                w!("yestkvm-file-drag"),
                WS_POPUP,
                0,
                0,
                HALF_SIZE * 2,
                HALF_SIZE * 2,
                None,
                None,
                Some(instance),
                None,
            )?;
            // Alpha 0 would let the cursor through to the window below.
            SetLayeredWindowAttributes(window, COLORREF(0), 1, LWA_ALPHA)?;
            Ok(window)
        }
    }

    fn show_at(window: HWND, x: i32, y: i32, for_ms: u32) {
        // SAFETY: Moves and shows our own window without activating it.
        unsafe {
            let _ = SetWindowPos(
                window,
                Some(HWND_TOPMOST),
                x - HALF_SIZE,
                y - HALF_SIZE,
                HALF_SIZE * 2,
                HALF_SIZE * 2,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            SetTimer(Some(window), HIDE_TIMER, for_ms, None);
        }
    }

    fn hide(window: HWND) {
        // SAFETY: Hides our own window.
        unsafe {
            let _ = KillTimer(Some(window), HIDE_TIMER);
            let _ = ShowWindow(window, SW_HIDE);
        }
    }

    fn run_command(window: HWND, command: Command) {
        match command {
            Command::Catch(x, y) => show_at(window, x, y, CATCH_MS),
            Command::Start(manifest) => {
                TO_START.set(
                    with_state(|s| Arc::clone(&s.fetcher))
                        .map(|fetcher| virtual_files(manifest, fetcher)),
                );
                let mut at = POINT::default();
                // SAFETY: Plain query into a local.
                if unsafe { GetCursorPos(&mut at) }.is_ok() {
                    show_at(window, at.x, at.y, START_MS);
                    report(FileDragEvent::Ready);
                }
            }
        }
    }

    fn drag(window: HWND) {
        let (Some(files), Some(cancelled)) =
            (TO_START.take(), with_state(|s| Arc::clone(&s.cancelled)))
        else {
            return;
        };
        let source = IDropSource::from(DragSource { cancelled });
        // The files must land on what is below this window.
        hide(window);
        let mut effect = DROPEFFECT_NONE;
        // SAFETY: Both objects live until the call returns. It runs its own message loop, so no
        // state may be borrowed here.
        let result = unsafe { DoDragDrop(&files, &source, DROPEFFECT_COPY, &mut effect) };
        tracing::info!(?result, ?effect, "file drag from the other PC ended");
        report(FileDragEvent::Finished);
    }

    unsafe extern "system" fn wnd_proc(
        window: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_APP_COMMAND => {
                while let Some(Ok(command)) = with_state(|s| s.commands.try_recv()) {
                    run_command(window, command);
                }
                LRESULT(0)
            }
            WM_TIMER => {
                hide(window);
                TO_START.set(None);
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                drag(window);
                LRESULT(0)
            }
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_CLOSE => {
                // SAFETY: Ends this thread's message loop.
                unsafe { PostQuitMessage(0) };
                LRESULT(0)
            }
            // SAFETY: Default handling for everything else.
            _ => unsafe { DefWindowProcW(window, msg, wparam, lparam) },
        }
    }

    #[implement(IDropSource)]
    struct DragSource {
        cancelled: Arc<AtomicBool>,
    }

    impl IDropSource_Impl for DragSource_Impl {
        fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
            if escape.as_bool() || self.cancelled.load(Ordering::Acquire) {
                DRAGDROP_S_CANCEL
            } else if keys.0 & MK_LBUTTON.0 == 0 {
                DRAGDROP_S_DROP
            } else {
                S_OK
            }
        }

        fn GiveFeedback(&self, _effect: DROPEFFECT) -> HRESULT {
            DRAGDROP_S_USEDEFAULTCURSORS
        }
    }

    /// Full paths of the files in `data`, `None` when it holds something else.
    fn dragged_paths(data: &IDataObject) -> Option<Vec<PathBuf>> {
        let format = FORMATETC {
            cfFormat: CF_HDROP,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        // SAFETY: Standard data transfer calls; the medium is released once the paths are copied.
        unsafe {
            if data.QueryGetData(&format) != S_OK {
                return None;
            }
            let mut medium = data.GetData(&format).ok()?;
            let drop = HDROP(medium.u.hGlobal.0);
            let count = DragQueryFileW(drop, u32::MAX, None);
            let paths = (0..count)
                .map(|i| {
                    let mut name = vec![0u16; DragQueryFileW(drop, i, None) as usize + 1];
                    let len = DragQueryFileW(drop, i, Some(&mut name)) as usize;
                    PathBuf::from(std::ffi::OsString::from_wide(&name[..len]))
                })
                .collect::<Vec<_>>();
            ReleaseStgMedium(&mut medium);
            (!paths.is_empty()).then_some(paths)
        }
    }

    /// Takes files dropped on the catch window. The files themselves stay where they are.
    #[implement(IDropTarget)]
    struct CatchTarget;

    impl CatchTarget_Impl {
        fn set_effect(effect: *mut DROPEFFECT, take: bool) {
            // SAFETY: OLE passes a writable effect.
            if let Some(effect) = unsafe { effect.as_mut() } {
                *effect = if take && effect.0 & DROPEFFECT_COPY.0 != 0 {
                    DROPEFFECT_COPY
                } else {
                    DROPEFFECT_NONE
                };
            }
        }
    }

    impl IDropTarget_Impl for CatchTarget_Impl {
        fn DragEnter(
            &self,
            data: Ref<IDataObject>,
            keys: MODIFIERKEYS_FLAGS,
            _at: &POINTL,
            effect: *mut DROPEFFECT,
        ) -> windows::core::Result<()> {
            let has_files =
                keys.0 & MK_LBUTTON.0 != 0 && data.as_ref().and_then(dragged_paths).is_some();
            Self::set_effect(effect, has_files);
            // SAFETY: OLE passes a readable effect, set just above.
            if unsafe { effect.as_ref() }.is_some_and(|e| *e == DROPEFFECT_COPY) {
                report(FileDragEvent::Caught);
            }
            Ok(())
        }

        fn DragOver(
            &self,
            _keys: MODIFIERKEYS_FLAGS,
            _at: &POINTL,
            effect: *mut DROPEFFECT,
        ) -> windows::core::Result<()> {
            Self::set_effect(effect, true);
            Ok(())
        }

        fn DragLeave(&self) -> windows::core::Result<()> {
            Ok(())
        }

        fn Drop(
            &self,
            data: Ref<IDataObject>,
            _keys: MODIFIERKEYS_FLAGS,
            _at: &POINTL,
            effect: *mut DROPEFFECT,
        ) -> windows::core::Result<()> {
            let paths = data.as_ref().and_then(dragged_paths);
            Self::set_effect(effect, paths.is_some());
            if let Some(paths) = paths {
                report(FileDragEvent::Taken(paths));
            }
            Ok(())
        }
    }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;
    use crate::clipboard_files::tests::{TempDir, loopback, pattern};
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::{DRAGDROP_S_DROP, HWND, POINT, S_OK};
    use windows::Win32::System::Com::IDataObject;
    use windows::Win32::System::Ole::{
        DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, DoDragDrop, IDropSource, IDropSource_Impl,
        IDropTarget, OleInitialize, OleUninitialize, RegisterDragDrop, RevokeDragDrop,
    };
    use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_MOUSE, MOUSE_EVENT_FLAGS, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
        MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput,
    };
    use windows::Win32::UI::Shell::{
        BHID_DataObject, BHID_SFUIObject, IShellItem, SHCreateItemFromParsingName,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, GetCursorPos, MSG, PM_REMOVE,
        PeekMessageW, SetCursorPos, WS_EX_NOACTIVATE, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
    };
    use windows::core::{BOOL, HRESULT, HSTRING, implement, w};

    fn mouse(flags: MOUSE_EVENT_FLAGS, dx: i32) {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dwFlags: flags,
                    ..Default::default()
                },
            },
        };
        // SAFETY: One valid input.
        unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
    }

    #[implement(IDropSource)]
    struct Source;

    impl IDropSource_Impl for Source_Impl {
        fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
            use windows::Win32::Foundation::DRAGDROP_S_CANCEL;
            if escape.as_bool() {
                DRAGDROP_S_CANCEL
            } else if keys.0 & MK_LBUTTON.0 == 0 {
                DRAGDROP_S_DROP
            } else {
                S_OK
            }
        }

        fn GiveFeedback(&self, _: DROPEFFECT) -> HRESULT {
            windows::Win32::Foundation::DRAGDROP_S_USEDEFAULTCURSORS
        }
    }

    fn shell_item(path: &Path) -> IShellItem {
        // SAFETY: Plain shell lookup of an existing path.
        unsafe { SHCreateItemFromParsingName(&HSTRING::from(path), None) }.expect("shell item")
    }

    fn pump_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
        let start = Instant::now();
        while !done() {
            if start.elapsed() > limit {
                return false;
            }
            let mut msg = MSG::default();
            // SAFETY: Message loop of this thread.
            unsafe {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    /// The whole way with real drags: a file dragged from a window here is caught, and dragged
    /// on with the content coming through the other PC's reader into a folder.
    #[test]
    #[ignore = "moves the mouse and holds its button; run while nobody uses the PC"]
    fn files_are_taken_from_a_real_drag_and_dropped_by_another() {
        const WAIT: Duration = Duration::from_secs(3);
        let (from, to) = (TempDir::new("drag-from"), TempDir::new("drag-to"));
        let data = pattern(700_000, 5);
        let file = from.0.join("photo.bin");
        std::fs::write(&file, &data).unwrap();
        let lb = loopback(std::slice::from_ref(&file));
        let port = Arc::new(FileDrag::new(Arc::clone(&lb.fetcher)).expect("drag window"));
        let events = port.events().clone();

        let mut before = POINT::default();
        // SAFETY: OLE and window calls on this thread, with the clean-up at the end.
        let window: HWND = unsafe {
            OleInitialize(None).unwrap();
            GetCursorPos(&mut before).unwrap();
            let window = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!("yestkvm drag test"),
                WS_POPUP | WS_VISIBLE,
                200,
                200,
                400,
                400,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            SetCursorPos(400, 400).unwrap();
            window
        };
        pump_until(Duration::from_millis(200), || false);

        // First PC: a program drags the file and it is held at the edge.
        let seen = Arc::new(Mutex::new(Vec::new()));
        let hand = {
            let (seen, events, port) = (Arc::clone(&seen), events.clone(), Arc::clone(&port));
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                mouse(MOUSEEVENTF_MOVE, 1);
                port.catch(400, 400);
                for _ in 0..2 {
                    let event = events.recv_timeout(WAIT);
                    // Always let go, or a failure would leave the button down.
                    mouse(MOUSEEVENTF_LEFTUP, 0);
                    seen.lock().unwrap().extend(event);
                }
            })
        };
        mouse(MOUSEEVENTF_LEFTDOWN, 0);
        let mut effect = DROPEFFECT_NONE;
        // SAFETY: Both objects outlive the call.
        let result = unsafe {
            let files: IDataObject = shell_item(&file)
                .BindToHandler(None, &BHID_DataObject)
                .unwrap();
            DoDragDrop(
                &files,
                &IDropSource::from(Source),
                DROPEFFECT_COPY,
                &mut effect,
            )
        };
        hand.join().unwrap();

        // Second PC: the drag goes on there and ends over a folder.
        // SAFETY: Registers our own window on its thread.
        unsafe {
            let folder: IDropTarget = shell_item(&to.0)
                .BindToHandler(None, &BHID_SFUIObject)
                .unwrap();
            RegisterDragDrop(window, &folder).unwrap();
        }
        port.start(lb.manifest.clone());
        let ready = events.recv_timeout(WAIT);
        mouse(MOUSEEVENTF_LEFTDOWN, 0);
        let let_go = Arc::new(AtomicBool::new(false));
        let release = {
            let let_go = Arc::clone(&let_go);
            std::thread::spawn(move || {
                for _ in 0..20 {
                    std::thread::sleep(Duration::from_millis(20));
                    mouse(MOUSEEVENTF_MOVE, 2);
                }
                mouse(MOUSEEVENTF_LEFTUP, 0);
                let_go.store(true, Ordering::Release);
            })
        };
        let copy = to.0.join("photo.bin");
        let arrived = pump_until(Duration::from_secs(10), || {
            let_go.load(Ordering::Acquire) && std::fs::read(&copy).is_ok_and(|got| got == data)
        });
        release.join().unwrap();
        let finished = events.recv_timeout(WAIT);

        // SAFETY: Undoes the set-up above.
        unsafe {
            let _ = RevokeDragDrop(window);
            let _ = DestroyWindow(window);
            let _ = SetCursorPos(before.x, before.y);
            OleUninitialize();
        }
        assert_eq!(result, DRAGDROP_S_DROP);
        assert_eq!(effect, DROPEFFECT_COPY);
        assert_eq!(
            *seen.lock().unwrap(),
            [FileDragEvent::Caught, FileDragEvent::Taken(vec![file])]
        );
        assert_eq!(ready, Ok(FileDragEvent::Ready));
        assert!(arrived, "the dropped file did not arrive");
        assert_eq!(finished, Ok(FileDragEvent::Finished));
    }
}
