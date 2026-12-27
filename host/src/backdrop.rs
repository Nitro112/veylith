//! Black backdrop covering the virtual display behind the game (R-10), so the
//! user's wallpaper and desktop icons are never streamed. Bottom of the
//! z-order, no taskbar button, never activated. The (topmost) taskbar is
//! hidden by Windows only while a fullscreen window is in the foreground;
//! that remains an open item for windowed games.
//!
//! Staying at the bottom: WM_WINDOWPOSCHANGING only covers moves of the
//! backdrop itself. A window can also end up *below* it, e.g. a game that
//! creates its window while another program has the focus (seen with one
//! game: it rendered 40 fps, the stream got 1 frame per 5 s and
//! stayed black). Every [`RESINK_MS`] the backdrop checks the windows below it
//! and goes back to the bottom if a visible one overlaps the virtual display.

use anyhow::Result;
use veylith_display::Rect;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{BLACK_BRUSH, GetStockObject, HBRUSH};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GW_HWNDNEXT, GetClassNameW, GetMessageW,
    GetWindow, GetWindowRect, HWND_BOTTOM, IsWindowVisible, MSG, PostThreadMessageW, RegisterClassExW,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetTimer, SetWindowPos, TranslateMessage, WM_MOUSEACTIVATE, WM_QUIT,
    WM_TIMER, WM_WINDOWPOSCHANGING, WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP, WS_VISIBLE,
    MA_NOACTIVATE, WINDOWPOS,
};

/// How often the backdrop checks that no window has slipped below it.
const RESINK_MS: u32 = 500;
const RESINK_TIMER: usize = 1;

/// Shell windows ignored below the backdrop: the desktop (always lowest) and
/// taskbars (better hidden behind the backdrop than streamed).
fn is_shell(h: HWND) -> bool {
    let mut buf = [0u16; 32];
    let n = unsafe { GetClassNameW(h, &mut buf) } as usize;
    let class = String::from_utf16_lossy(&buf[..n.min(buf.len())]);
    matches!(class.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd")
}

/// True if a visible, non-desktop window below `hwnd` overlaps it.
fn window_below(hwnd: HWND) -> Option<HWND> {
    unsafe {
        let mut me = RECT::default();
        GetWindowRect(hwnd, &mut me).ok()?;
        let mut cur = GetWindow(hwnd, GW_HWNDNEXT).ok();
        while let Some(h) = cur {
            if h.is_invalid() {
                break;
            }
            if IsWindowVisible(h).as_bool() && !is_shell(h) {
                let mut r = RECT::default();
                if GetWindowRect(h, &mut r).is_ok()
                    && r.left < me.right && r.right > me.left && r.top < me.bottom && r.bottom > me.top
                {
                    return Some(h);
                }
            }
            cur = GetWindow(h, GW_HWNDNEXT).ok();
        }
        None
    }
}
use windows::core::w;

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_TIMER if wp.0 == RESINK_TIMER => {
                if let Some(below) = window_below(hwnd) {
                    static LAST: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
                    if LAST.swap(below.0 as usize, std::sync::atomic::Ordering::Relaxed) != below.0 as usize {
                        tracing::info!(below = below.0 as usize, "backdrop: a window was below it; back to the bottom");
                    }
                    let _ = SetWindowPos(hwnd, Some(HWND_BOTTOM), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                }
                LRESULT(0)
            }
            // Stay at the bottom whatever happens.
            WM_WINDOWPOSCHANGING => {
                let pos = &mut *(lp.0 as *mut WINDOWPOS);
                pos.hwndInsertAfter = HWND_BOTTOM;
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

pub struct Backdrop {
    thread_id: u32,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Backdrop {
    pub fn show(rect: Rect) -> Result<Self> {
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::Builder::new().name("backdrop".into()).spawn(move || unsafe {
            let instance = GetModuleHandleW(None).unwrap_or_default();
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wndproc),
                hInstance: instance.into(),
                hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
                lpszClassName: w!("VeylithBackdrop"),
                ..Default::default()
            };
            RegisterClassExW(&wc);
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("VeylithBackdrop"),
                w!(""),
                WS_POPUP | WS_VISIBLE,
                rect.left,
                rect.top,
                rect.width(),
                rect.height(),
                None,
                None,
                Some(instance.into()),
                None,
            );
            if let Ok(h) = hwnd {
                let _ = SetWindowPos(h, Some(HWND_BOTTOM), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                SetTimer(Some(h), RESINK_TIMER, RESINK_MS, None);
            }
            let _ = tx.send(GetCurrentThreadId());
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if let Ok(h) = hwnd {
                let _ = DestroyWindow(h);
            }
        })?;
        Ok(Self { thread_id: rx.recv()?, thread: Some(thread) })
    }
}

impl Drop for Backdrop {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
