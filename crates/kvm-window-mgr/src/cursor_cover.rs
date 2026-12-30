//! Hides the cursor of this PC while the mouse is on another one.
//!
//! Windows asks the window under the cursor how it looks. So a small window that cannot be seen,
//! with an empty cursor, lies where the cursor waits. It also keeps what is below from noticing the
//! cursor and showing a tooltip. The cursor is back as soon as it moves away, and when Yest KVM is
//! closed or killed. Hiding the cursors of Windows itself could leave a PC without one.

use std::cell::Cell;
use std::sync::OnceLock;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateCursor, CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, GetSystemMetrics,
    GetWindowRect, HWND_TOPMOST, IsWindowVisible, KillTimer, LWA_ALPHA, MSG, PostMessageW,
    RegisterClassW, SM_CXCURSOR, SM_CYCURSOR, SW_HIDE, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE,
    SWP_SHOWWINDOW, SetLayeredWindowAttributes, SetTimer, SetWindowPos, ShowWindow,
    ShowWindowAsync, WM_APP, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WindowFromPoint,
};
use windows::core::w;

/// The cursor may land a pixel or two next to where it was sent.
const REACH: i32 = 3;
const WM_COVERS: u32 = WM_APP + 1;
const TIMER: usize = 1;
const LOOK_EVERY_MS: u32 = 100;
/// How many looks the cursor gets to arrive.
const ARRIVES_WITHIN: u32 = 5;

/// One for all connections, because there is one cursor.
static COVER: OnceLock<Option<isize>> = OnceLock::new();

/// Hides the cursor while it is at `place`, or shows it again.
pub fn cover_cursor(place: Option<(i32, i32)>) {
    let Some((x, y)) = place else {
        if let Some(hwnd) = COVER.get().copied().flatten() {
            // SAFETY: Hides our own window without waiting for its thread.
            unsafe {
                let _ = ShowWindowAsync(to_hwnd(hwnd), SW_HIDE);
            }
        }
        return;
    };
    let Some(hwnd) = COVER.get_or_init(open).map(to_hwnd) else {
        return;
    };
    // SAFETY: Moves our own window without waiting for its thread.
    unsafe {
        if IsWindowVisible(hwnd).as_bool() && WindowFromPoint(POINT { x, y }) == hwnd {
            return;
        }
        let size = 2 * REACH + 1;
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            x - REACH,
            y - REACH,
            size,
            size,
            SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_ASYNCWINDOWPOS,
        );
        let _ = PostMessageW(Some(hwnd), WM_COVERS, WPARAM(0), LPARAM(0));
    }
}

fn to_hwnd(raw: isize) -> HWND {
    HWND(raw as *mut core::ffi::c_void)
}

fn open() -> Option<isize> {
    let (tx, rx) = flume::bounded(1);
    std::thread::Builder::new()
        .name("yestkvm-cursor-cover".into())
        .spawn(move || {
            // SAFETY: A window and its messages on this thread, until the process ends.
            unsafe {
                let hwnd = create();
                let _ = tx.send(hwnd.map(|h| h.0 as isize));
                if hwnd.is_none() {
                    return;
                }
                let mut msg = MSG::default();
                while GetMessageW(&raw mut msg, None, 0, 0).0 > 0 {
                    DispatchMessageW(&raw const msg);
                }
            }
        })
        .ok()?;
    rx.recv().ok().flatten()
}

unsafe fn create() -> Option<HWND> {
    // SAFETY: The masks have the size that the cursor is created with.
    unsafe {
        let (width, height) = (GetSystemMetrics(SM_CXCURSOR), GetSystemMetrics(SM_CYCURSOR));
        let bytes = (width.max(1) as usize).div_ceil(16) * 2 * height.max(1) as usize;
        let (and, xor) = (vec![0xFFu8; bytes], vec![0u8; bytes]);
        let empty = CreateCursor(
            None,
            0,
            0,
            width,
            height,
            and.as_ptr().cast(),
            xor.as_ptr().cast(),
        )
        .ok()?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(cover_proc),
            hCursor: empty,
            lpszClassName: w!("yestkvm_cursor_cover"),
            ..Default::default()
        };
        RegisterClassW(&raw const class);
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            class.lpszClassName,
            None,
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            None,
            None,
        )
        .ok()?;
        // With nothing at all to see, the cursor would be on the window below.
        SetLayeredWindowAttributes(hwnd, COLORREF(0), 1, LWA_ALPHA).ok()?;
        Some(hwnd)
    }
}

unsafe extern "system" fn cover_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    thread_local! {
        /// Looks taken while the cursor was not there yet. `None` once it was.
        static WAITING: Cell<Option<u32>> = const { Cell::new(None) };
    }
    // SAFETY: Works on its own window, on the thread that created it.
    unsafe {
        match msg {
            WM_COVERS => {
                WAITING.set(Some(0));
                SetTimer(Some(hwnd), TIMER, LOOK_EVERY_MS, None);
                LRESULT(0)
            }
            WM_TIMER => {
                let mut rect = RECT::default();
                let _ = GetWindowRect(hwnd, &raw mut rect);
                let here = crate::windows::cursor_pos().is_some_and(|(x, y)| {
                    (rect.left..rect.right).contains(&x) && (rect.top..rect.bottom).contains(&y)
                });
                let looks = WAITING.get();
                let visible = IsWindowVisible(hwnd).as_bool();
                if visible && here {
                    WAITING.set(None);
                } else if visible && looks.is_some_and(|n| n < ARRIVES_WITHIN) {
                    WAITING.set(looks.map(|n| n + 1));
                } else {
                    // Someone uses the mouse of this PC.
                    let _ = KillTimer(Some(hwnd), TIMER);
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use windows::Win32::UI::WindowsAndMessaging::{
        CURSORINFO, GCLP_HCURSOR, GetClassLongPtrW, GetCursorInfo,
    };

    fn shown_cursor() -> isize {
        let mut info = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: Only reads state.
        unsafe { GetCursorInfo(&raw mut info) }.unwrap();
        info.hCursor.0 as isize
    }

    /// Leaves the mouse where it is. Don't touch it for a second.
    #[test]
    #[ignore = "hides the cursor for half a second: cargo test -p kvm-window-mgr -- --ignored hides_the_cursor"]
    fn hides_the_cursor_where_it_waits() {
        let settle = || std::thread::sleep(Duration::from_millis(250));
        let place = crate::windows::cursor_pos().unwrap();
        let before = shown_cursor();
        cover_cursor(Some(place));
        settle();
        let cover = to_hwnd(COVER.get().copied().flatten().unwrap());
        // SAFETY: Reads the class of our own window.
        let empty = unsafe { GetClassLongPtrW(cover, GCLP_HCURSOR) } as isize;
        assert_eq!(
            crate::windows::cursor_pos(),
            Some(place),
            "mouse moved, try again"
        );
        assert_eq!(shown_cursor(), empty, "still shown");
        settle();
        assert_eq!(shown_cursor(), empty, "came back by itself");

        cover_cursor(None);
        settle();
        assert_eq!(shown_cursor(), before, "not back");

        // The cursor is somewhere else: the window does not stay behind.
        cover_cursor(Some((place.0 + 50, place.1 + 50)));
        settle();
        assert_eq!(shown_cursor(), before);
        std::thread::sleep(Duration::from_millis(700));
        // SAFETY: Reads the state of our own window.
        assert!(!unsafe { IsWindowVisible(cover) }.as_bool());
    }
}
