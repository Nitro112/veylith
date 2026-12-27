//! Notification-area (tray) icon for `veylith-host serve --tray`: shows the host
//! status in its tooltip; left-click or "Open dashboard" opens the dashboard
//! window; "Quit" (graceful shutdown: the running
//! session is stopped and cleaned up). Documented Win32 APIs only:
//! Shell_NotifyIconW, CreateWindowExW (message window), TrackPopupMenu.

use std::sync::Mutex;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DispatchMessageW, GetCursorPos,
    GetMessageW, HWND_MESSAGE, IDI_APPLICATION, KillTimer, LoadIconW, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG,
    PostQuitMessage, RegisterClassExW, SetForegroundWindow, SetTimer, TPM_BOTTOMALIGN, TPM_RIGHTBUTTON,
    TrackPopupMenu, TranslateMessage, WM_APP, WM_COMMAND, WM_CONTEXTMENU, WM_LBUTTONUP, WM_RBUTTONUP, WM_TIMER,
    WNDCLASSEXW, WINDOW_EX_STYLE, WINDOW_STYLE,
};
use windows::core::{HSTRING, w};

static STATUS: Mutex<String> = Mutex::new(String::new());
const WM_TRAY: u32 = WM_APP + 1;
const ID_QUIT: usize = 1;
const ID_DASHBOARD: usize = 2;

/// Sets the status shown in the tooltip (cheap; read by the tray thread).
pub fn set_status(s: impl Into<String>) {
    *STATUS.lock().unwrap() = s.into();
}

fn status() -> String {
    let s = STATUS.lock().unwrap();
    if s.is_empty() { "Veylith host".into() } else { format!("Veylith: {s}") }
}

/// The tray icon, loaded once: `LoadImageW` without LR_SHARED creates a new icon (USER + GDI objects)
/// on every call, and the 1 s tooltip refresh used to call it each time, exhausting the process's
/// 10,000 GDI objects after a few hours (default icon, blank tray menu).
fn tray_icon() -> windows::Win32::UI::WindowsAndMessaging::HICON {
    static ICON: std::sync::OnceLock<isize> = std::sync::OnceLock::new();
    let h = *ICON.get_or_init(|| load_tray_icon().0 as isize);
    windows::Win32::UI::WindowsAndMessaging::HICON(h as *mut core::ffi::c_void)
}

/// The Veylith icon (resource 1, host/build.rs) at the small-icon size; the stock app icon if missing.
fn load_tray_icon() -> windows::Win32::UI::WindowsAndMessaging::HICON {
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, HICON, IMAGE_ICON, LR_DEFAULTCOLOR, LoadImageW, SM_CXSMICON, SM_CYSMICON,
    };
    unsafe {
        let module = GetModuleHandleW(None).ok();
        let (w, h) = (GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON));
        match LoadImageW(module.map(Into::into), windows::core::PCWSTR(1 as *const u16), IMAGE_ICON, w, h, LR_DEFAULTCOLOR) {
            Ok(h) => HICON(h.0),
            Err(_) => LoadIconW(None, IDI_APPLICATION).unwrap_or_default(),
        }
    }
}

fn icon_data(hwnd: HWND) -> NOTIFYICONDATAW {
    let mut nid = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: tray_icon(),
        ..Default::default()
    };
    let tip: Vec<u16> = status().encode_utf16().take(127).collect();
    nid.szTip[..tip.len()].copy_from_slice(&tip);
    nid
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_TRAY if lp.0 as u32 == WM_LBUTTONUP => {
                crate::dashboard::show();
                LRESULT(0)
            }
            WM_TRAY if matches!(lp.0 as u32, WM_RBUTTONUP | WM_CONTEXTMENU) => {
                let menu = CreatePopupMenu().unwrap_or_default();
                let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, &HSTRING::from(status()));
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
                let _ = AppendMenuW(menu, MF_STRING, ID_DASHBOARD, w!("Open dashboard"));
                let _ = AppendMenuW(menu, MF_STRING, ID_QUIT, w!("Quit (stops any running game)"));
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                let _ = SetForegroundWindow(hwnd); // so the menu closes when clicking elsewhere
                let _ = TrackPopupMenu(menu, TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, pt.x, pt.y, None, hwnd, None);
                let _ = DestroyMenu(menu);
                LRESULT(0)
            }
            WM_COMMAND if wp.0 & 0xffff == ID_DASHBOARD => {
                crate::dashboard::show();
                LRESULT(0)
            }
            WM_COMMAND if wp.0 & 0xffff == ID_QUIT => {
                tracing::info!("Quit chosen in the tray menu");
                crate::platform::request_stop();
                LRESULT(0)
            }
            WM_TIMER => {
                if crate::platform::stop_requested() {
                    let _ = KillTimer(Some(hwnd), 1);
                    PostQuitMessage(0);
                } else {
                    // Only when the tooltip text changed.
                    static LAST: Mutex<String> = Mutex::new(String::new());
                    let now = status();
                    let mut last = LAST.lock().unwrap();
                    if *last != now {
                        let _ = Shell_NotifyIconW(NIM_MODIFY, &icon_data(hwnd));
                        *last = now;
                    }
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

/// Starts the tray icon on its own thread; it removes itself on shutdown.
pub fn start() -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("tray".into())
        .spawn(|| unsafe {
            let instance = GetModuleHandleW(None).unwrap_or_default();
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wndproc),
                hInstance: instance.into(),
                lpszClassName: w!("VeylithTray"),
                ..Default::default()
            };
            RegisterClassExW(&wc);
            let Ok(hwnd) = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("VeylithTray"),
                w!("Veylith"),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(instance.into()),
                None,
            ) else {
                tracing::warn!("tray window could not be created");
                return;
            };
            if !Shell_NotifyIconW(NIM_ADD, &icon_data(hwnd)).as_bool() {
                tracing::warn!("tray icon could not be added");
            }
            let _ = SetTimer(Some(hwnd), 1, 1000, None);
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let _ = Shell_NotifyIconW(NIM_DELETE, &icon_data(hwnd));
        })
        .expect("spawning tray thread")
}
