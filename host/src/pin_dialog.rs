//! Shows the pairing PIN on the host PC so `veylith-host serve` can run without a visible console.
//! Normally a themed window from the dashboard UI thread (`dashboard::show_pin`); if that is not
//! running, a topmost Windows message box (MessageBoxW / FindWindowW / PostMessageW, documented
//! Win32 APIs). The PIN is only displayed locally.

use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND, MB_TOPMOST, MessageBoxW, PostMessageW, WM_CLOSE,
};
use windows::core::{HSTRING, PCWSTR};

const TITLE: &str = "Veylith pairing";

/// A message box was shown (the themed window has the same title, so `close_box` must not run
/// for it: it finds the window by title).
static BOX_SHOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Shows the PIN for `secs` seconds (the themed window, else a message box on its own thread).
pub fn show(pin: &str, device: &str, secs: u32) {
    if crate::dashboard::show_pin(pin, device, secs) {
        return;
    }
    close_box();
    BOX_SHOWN.store(true, std::sync::atomic::Ordering::Relaxed);
    let text = format!(
        "Pairing request from \"{device}\".\n\nEnter this PIN on the TV:\n\n        {pin}\n\nValid for 120 seconds. If you did not start pairing, close this window and ignore the request."
    );
    let _ = std::thread::Builder::new().name("pin-dialog".into()).spawn(move || unsafe {
        MessageBoxW(None, &HSTRING::from(text), &HSTRING::from(TITLE), MB_OK | MB_ICONINFORMATION | MB_TOPMOST | MB_SETFOREGROUND);
    });
}

/// Pairing finished (`success`), failed or expired: the themed window shows the outcome and closes
/// itself; the message box is closed.
pub fn finished(success: bool) {
    crate::dashboard::pin_done(success);
    close_box();
}

fn close_box() {
    if !BOX_SHOWN.swap(false, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    unsafe {
        if let Ok(hwnd) = FindWindowW(PCWSTR::null(), &HSTRING::from(TITLE)) {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}
