//! Instant window placement via an out-of-context WinEvent hook (R-9).
//!
//! `SetWinEventHook(EVENT_OBJECT_CREATE..EVENT_OBJECT_SHOW, WINEVENT_OUTOFCONTEXT)`
//! is a documented accessibility API: no code is injected into other
//! processes; callbacks run on our hook thread's message loop. When a new
//! top-level window of the launched app is created or shown, it is moved onto
//! the virtual display immediately, ideally before its first paint on a
//! physical monitor. The polling [`crate::testbed::WindowGuard`] remains as a
//! backstop.

use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use veylith_display::Rect;
use tracing::{info, warn};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    CHILDID_SELF, DispatchMessageW, EVENT_OBJECT_CREATE, EVENT_OBJECT_SHOW, GA_ROOT, GetAncestor, GetMessageW, MSG,
    OBJID_WINDOW, PostThreadMessageW, TranslateMessage, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_QUIT,
    GetWindowThreadProcessId,
};

use crate::platform;

pub struct HookTarget {
    pub job: isize,
    pub preexisting: HashSet<isize>,
    pub match_exe: Option<String>,
    pub rect: Rect,
}

static TARGET: Mutex<Option<HookTarget>> = Mutex::new(None);
pub static MOVED_AT_CREATE: AtomicU64 = AtomicU64::new(0);
pub static MOVED_AT_SHOW: AtomicU64 = AtomicU64::new(0);

fn adopts(t: &HookTarget, hwnd: isize, pid: u32) -> bool {
    if t.preexisting.contains(&hwnd) || pid == std::process::id() {
        return false;
    }
    if platform::job_contains(HANDLE(t.job as *mut std::ffi::c_void), pid) {
        return true;
    }
    let Some(m) = &t.match_exe else { return false };
    platform::process_image(pid).is_some_and(|img| {
        let img = img.to_ascii_lowercase();
        img.starts_with(m.as_str()) || img.rsplit('\\').next() == Some(m.as_str())
    })
}

unsafe extern "system" fn on_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if hwnd.is_invalid() || id_object != OBJID_WINDOW.0 || id_child != CHILDID_SELF as i32 {
        return;
    }
    unsafe {
        if GetAncestor(hwnd, GA_ROOT) != hwnd {
            return; // child control, not a top-level window
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let guard = TARGET.lock().unwrap();
        let Some(t) = guard.as_ref() else { return };
        if !adopts(t, hwnd.0 as isize, pid) {
            return;
        }
        let mut r = windows::Win32::Foundation::RECT::default();
        let _ = windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut r);
        let cur = Rect { left: r.left, top: r.top, right: r.right, bottom: r.bottom };
        // Already there, or a zero-size (hidden helper) window: nothing to do.
        if t.rect.contains(&cur) || cur.width() == 0 || cur.height() == 0 {
            return;
        }
        if platform::translate_window(hwnd.0 as isize, t.rect).is_ok() {
            let at = if event == EVENT_OBJECT_CREATE { &MOVED_AT_CREATE } else { &MOVED_AT_SHOW };
            at.fetch_add(1, Ordering::Relaxed);
            info!(hwnd = hwnd.0 as isize, pid, event = if event == EVENT_OBJECT_CREATE { "create" } else { "show" }, from = ?cur, "hook moved window to the virtual display");
        }
    }
}

/// Running hook; dropping it unhooks and stops the thread.
pub struct WindowHook {
    thread_id: u32,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl WindowHook {
    pub fn start(target: HookTarget) -> anyhow::Result<Self> {
        *TARGET.lock().unwrap() = Some(target);
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::Builder::new().name("window-hook".into()).spawn(move || unsafe {
            let hook = SetWinEventHook(
                EVENT_OBJECT_CREATE,
                EVENT_OBJECT_SHOW,
                None,
                Some(on_event),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            );
            let _ = tx.send((GetCurrentThreadId(), !hook.is_invalid()));
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if !hook.is_invalid() {
                let _ = UnhookWinEvent(hook);
            }
        })?;
        let (thread_id, ok) = rx.recv()?;
        if !ok {
            warn!("SetWinEventHook failed; relying on polling window guard");
        }
        Ok(Self { thread_id, thread: Some(thread) })
    }
}

impl Drop for WindowHook {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        *TARGET.lock().unwrap() = None;
    }
}
