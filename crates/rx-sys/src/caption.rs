//! Windows 11's snap layouts on the app's own "Maksymalizuj" button: the window tells Windows
//! where that button is (WM_NCHITTEST answers HTMAXBUTTON there), so the mouse over it arrives as
//! non-client messages, passed on to the app as hover and click.
//! Also moves and resizes the frameless window (`grab`).
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, Ordering::Relaxed};
use std::sync::OnceLock;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT as Bounds, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, ReleaseCapture, TrackMouseEvent, TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT, VK_LBUTTON};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::*;
pub use windows::Win32::UI::WindowsAndMessaging::{HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT};

const SUBCLASS: usize = 0x5258_4d58;
// one main window per process, and all of it is touched on that window's thread
static RECT: [AtomicI32; 4] = [const { AtomicI32::new(0) }; 4];
static HOVER: AtomicBool = AtomicBool::new(false);
static PRESSED: AtomicBool = AtomicBool::new(false);
static CLICKED: AtomicBool = AtomicBool::new(false);
static WINDOW: AtomicIsize = AtomicIsize::new(0);
// a grab is asked for or under way; its message is still on the way to the window
static GRABBED: AtomicBool = AtomicBool::new(false);
static POSTED: AtomicBool = AtomicBool::new(false);
static RELEASED: AtomicBool = AtomicBool::new(false);
static REPAINT: OnceLock<fn()> = OnceLock::new();

/// Hooks the window's messages; `repaint` asks the app for a frame when hover or a click changed.
pub fn install(hwnd: isize, repaint: fn()) {
    let _ = REPAINT.set(repaint);
    if unsafe { SetWindowSubclass(HWND(hwnd as _), Some(caption), SUBCLASS, 0) }.as_bool() {
        WINDOW.store(hwnd, Relaxed);
    }
}

/// Hands the held left button to Windows, which moves (HTCAPTION) or resizes (HTLEFT...) the
/// window until it is let go. Not winit's drag_window: that one clears its "dragging" flag only
/// when a move really began, so a press let go too early could leave every later drag ignored.
pub fn grab(hit: u32) {
    let hwnd = WINDOW.load(Relaxed);
    if hwnd == 0 || GRABBED.swap(true, Relaxed) {
        return;
    }
    let mut pt = POINT::default();
    let _ = unsafe { GetCursorPos(&mut pt) };
    let lp = LPARAM((((pt.y as u16 as u32) << 16) | pt.x as u16 as u32) as i32 as isize);
    POSTED.store(true, Relaxed);
    // posted: Windows's move loop must not run inside the app's frame
    if unsafe { PostMessageW(Some(HWND(hwnd as _)), WM_NCLBUTTONDOWN, WPARAM(hit as usize), lp) }.is_err() {
        POSTED.store(false, Relaxed);
        GRABBED.store(false, Relaxed);
    }
}

/// Windows finished a `grab` since the last call. It kept the button's release to itself, so the
/// app has to tell egui, which would think the button still held and ignore the next drag.
pub fn take_release() -> bool {
    RELEASED.swap(false, Relaxed)
}

/// Where the button is now, in client pixels [left, top, right, bottom).
pub fn set_rect(r: [i32; 4]) {
    for (a, v) in RECT.iter().zip(r) {
        a.store(v, Relaxed);
    }
}

/// The mouse is over the button (egui does not see it there).
pub fn hovered() -> bool {
    HOVER.load(Relaxed)
}

/// The button was clicked with the mouse since the last call.
pub fn take_click() -> bool {
    CLICKED.swap(false, Relaxed)
}

fn inside(h: HWND, lp: LPARAM) -> bool {
    // screen coordinates, signed: a second monitor left of the main one is negative
    let mut pt = POINT { x: lp.0 as i16 as i32, y: (lp.0 >> 16) as i16 as i32 };
    let _ = unsafe { ScreenToClient(h, &mut pt) };
    let r = RECT.each_ref().map(|a| a.load(Relaxed));
    rx_core::caption_hit(r, pt.x, pt.y)
}

fn repaint() {
    if let Some(f) = REPAINT.get() {
        f();
    }
}

fn set_hover(on: bool) {
    if HOVER.swap(on, Relaxed) != on {
        repaint();
    }
}

unsafe extern "system" fn caption(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM, _id: usize, _data: usize) -> LRESULT {
    let on = wp.0 == HTMAXBUTTON as usize;
    match msg {
        WM_NCHITTEST if inside(h, lp) => return LRESULT(HTMAXBUTTON as isize),
        WM_NCMOUSEMOVE => {
            if on {
                // re-armed at every move, or a fast exit is missed
                let mut t = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE | TME_NONCLIENT, hwndTrack: h, dwHoverTime: 0 };
                let _ = unsafe { TrackMouseEvent(&mut t) };
            } else {
                PRESSED.store(false, Relaxed);
            }
            set_hover(on);
        }
        WM_NCMOUSELEAVE => {
            PRESSED.store(false, Relaxed);
            set_hover(false);
        }
        // the message from grab(), told from a real press on the maximise button by its hit code
        WM_NCLBUTTONDOWN if !on && POSTED.swap(false, Relaxed) => {
            // not held (let go in the meantime, or a touch, which is no mouse button): nothing to move
            if unsafe { GetKeyState(VK_LBUTTON.0 as i32) } < 0 {
                let _ = unsafe { ReleaseCapture() };
                // returns once the button is up
                unsafe { DefSubclassProc(h, msg, wp, lp) };
                // the mouse may have "left" the window meanwhile, and egui-winit drops every press
                // until it moves again; two places, as winit passes on only a changed one
                let (mut pt, mut r) = (POINT::default(), Bounds::default());
                let known = unsafe { GetCursorPos(&mut pt).is_ok() && ScreenToClient(h, &mut pt).as_bool() && GetClientRect(h, &mut r).is_ok() };
                if known && pt.x >= 0 && pt.x < r.right && pt.y >= 0 && pt.y < r.bottom {
                    for x in [pt.x ^ 1, pt.x] {
                        let _ = unsafe { PostMessageW(Some(h), WM_MOUSEMOVE, WPARAM(0), LPARAM(((pt.y << 16) | x) as isize)) };
                    }
                }
                RELEASED.store(true, Relaxed);
                repaint();
            }
            GRABBED.store(false, Relaxed);
            return LRESULT(0);
        }
        // never to DefWindowProc, which would track and draw its own old-style button
        WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK if on => {
            PRESSED.store(true, Relaxed);
            return LRESULT(0);
        }
        WM_NCLBUTTONUP if on => {
            if PRESSED.swap(false, Relaxed) {
                CLICKED.store(true, Relaxed);
                repaint();
            }
            return LRESULT(0);
        }
        WM_NCDESTROY => {
            let _ = unsafe { RemoveWindowSubclass(h, Some(caption), SUBCLASS) };
        }
        _ => {}
    }
    unsafe { DefSubclassProc(h, msg, wp, lp) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::w;
    use windows::Win32::UI::Input::KeyboardAndMouse::SetKeyboardState;

    unsafe extern "system" fn proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        unsafe { DefWindowProcW(h, msg, wp, lp) }
    }

    /// A press let go before Windows took it over must not block the next one (the title bar and
    /// the edges stopped answering). The app hears of a release only when Windows took the button:
    /// otherwise the real one reached it, and two at once are a double click.
    #[test]
    fn a_grab_let_go_too_early_leaves_the_next_one_working() {
        unsafe {
            let class = WNDCLASSW { lpfnWndProc: Some(proc), lpszClassName: w!("rx-test-grab"), ..Default::default() };
            assert_ne!(RegisterClassW(&class), 0);
            let h = CreateWindowExW(WINDOW_EX_STYLE(0), class.lpszClassName, None, WS_OVERLAPPEDWINDOW, 0, 0, 300, 200, None, None, None, None).unwrap();
            install(h.0 as isize, || {});
            for held in [false, false, true, true] {
                let mut keys = [0u8; 256];
                keys[VK_LBUTTON.0 as usize] = if held { 0x80 } else { 0 };
                SetKeyboardState(&keys).unwrap();
                grab(HTCAPTION);
                // ends Windows's move loop
                PostMessageW(Some(h), WM_LBUTTONUP, WPARAM(0), LPARAM(0)).unwrap();
                assert!(GRABBED.load(Relaxed));
                let mut m = MSG::default();
                while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&m);
                }
                assert!(!GRABBED.load(Relaxed) && !POSTED.load(Relaxed));
                assert_eq!(take_release(), held);
            }
            let _ = DestroyWindow(h);
        }
    }
}
