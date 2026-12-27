//! Native host dashboard window (tray → "Open dashboard", or `serve --dashboard`).
//!
//! A tao window hosting a WebView2 (Edge) view via wry. The UI is one embedded
//! HTML file served from the in-process `gs://` custom protocol (on Windows
//! WebView2 sees it as `http://gs.localhost/`, but no socket exists: requests
//! are answered by [`serve`] inside this process). The page talks to the host
//! through `window.ipc.postMessage` (JSON `{id, cmd, args}`); answers come
//! back as `window.__gsReply(id, ok, value)` via `evaluate_script`.
//!
//! Security: nothing listens on the network. Navigation away from the app
//! origin is refused and IPC from any other origin is ignored, so the UI
//! cannot be driven by web content.

use std::borrow::Cow;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::Result;
use serde_json::{Value, json};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::platform::windows::EventLoopBuilderExtWindows;
use tao::window::WindowBuilder;
use wry::WebViewBuilder;
use wry::http::{Request, Response, StatusCode};

const INDEX_HTML: &str = include_str!("dashboard.html");
const PIN_HTML: &str = include_str!("pin.html");
const PIN_SIZE: (f64, f64) = (440.0, 400.0);
const ORIGIN: &str = "http://gs.localhost";

/// What the dashboard can ask the host (implemented by `server::Host`).
pub trait Backend: Send + Sync {
    fn command(&self, cmd: &str, args: &Value) -> Result<Value>;
    /// (mime, bytes) of a game's artwork (`cover`, `hero`, `logo`, `header`).
    fn artwork(&self, game_id: &str, kind: &str) -> Option<(String, Vec<u8>)>;
}

enum UiEvent {
    Show,
    Eval(String),
    /// Open the pairing PIN window (replacing any open one).
    PinShow { pin: String, device: String, secs: u32 },
    /// Pairing ended: show "Paired" / "PIN no longer valid", then close after a moment.
    PinDone(bool),
    /// From the PIN page ("drag", "close") or the delayed close (generation).
    PinIpc(String),
    PinCloseIf(u64),
}

/// Opens the themed pairing PIN window; false if the dashboard UI is not running.
pub fn show_pin(pin: &str, device: &str, secs: u32) -> bool {
    send(UiEvent::PinShow { pin: pin.into(), device: device.into(), secs })
}

/// Pairing finished (`success`) or was abandoned; false if the dashboard UI is not running.
pub fn pin_done(success: bool) -> bool {
    send(UiEvent::PinDone(success))
}

fn send(e: UiEvent) -> bool {
    PROXY.get().is_some_and(|p| p.lock().unwrap().send_event(e).is_ok())
}

/// The pairing window: frameless, topmost, centred on the primary monitor; the page draws its own
/// title bar (drag and close go through IPC). Rounded corners via DWM (Windows 11; ignored before):
/// DwmSetWindowAttribute(DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND), see Microsoft Learn
/// "Apply rounded corners in desktop apps for Windows 11".
struct PinWindow {
    window: tao::window::Window,
    webview: wry::WebView,
    generation: u64,
}

fn open_pin_window(
    target: &tao::event_loop::EventLoopWindowTarget<UiEvent>,
    proxy: EventLoopProxy<UiEvent>,
    pin: &str,
    device: &str,
    secs: u32,
    generation: u64,
) -> Result<PinWindow> {
    use tao::platform::windows::WindowExtWindows;
    let window = WindowBuilder::new()
        .with_title("Veylith pairing")
        .with_window_icon(tao::window::Icon::from_rgba(include_bytes!("../assets/icon-64.rgba").to_vec(), 64, 64).ok())
        .with_inner_size(LogicalSize::new(PIN_SIZE.0, PIN_SIZE.1))
        .with_resizable(false)
        .with_decorations(false)
        .with_always_on_top(true)
        .with_visible(false)
        .build(target)?;
    if let Some(m) = target.primary_monitor() {
        let (mp, ms) = (m.position(), m.size());
        let ws = window.outer_size();
        window.set_outer_position(tao::dpi::PhysicalPosition::new(
            mp.x + (ms.width as i32 - ws.width as i32) / 2,
            mp.y + (ms.height as i32 - ws.height as i32) / 2,
        ));
    }
    unsafe {
        use windows::Win32::Graphics::Dwm::{DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute};
        let pref = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            windows::Win32::Foundation::HWND(window.hwnd() as *mut core::ffi::c_void),
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &pref as *const _ as *const core::ffi::c_void,
            size_of_val(&pref) as u32,
        );
    }
    // Data goes in a JSON script element; '<' escaped so a device name cannot close the element.
    let data = json!({ "pin": pin, "device": device, "secs": secs }).to_string().replace('<', "\\u003c");
    let html = PIN_HTML.replace("{{DATA}}", &data);
    let webview = WebViewBuilder::new()
        .with_background_color((13, 15, 19, 255))
        .with_html(html)
        // The page never navigates; refuse any attempt (links, scripts).
        .with_navigation_handler(|url| !(url.starts_with("http") || url.starts_with("file") || url.starts_with("gs:")))
        .with_ipc_handler(move |req: Request<String>| {
            let m = req.body().as_str();
            if m == "drag" || m == "close" {
                let _ = proxy.send_event(UiEvent::PinIpc(m.into()));
            }
        })
        .build(&window)?;
    window.set_visible(true);
    window.set_focus();
    Ok(PinWindow { window, webview, generation })
}

static PROXY: OnceLock<Mutex<EventLoopProxy<UiEvent>>> = OnceLock::new();

/// Starts the dashboard UI thread (window hidden unless `show_now`).
pub fn start(backend: Arc<dyn Backend>, show_now: bool) {
    let r = std::thread::Builder::new().name("dashboard".into()).spawn(move || {
        if let Err(e) = run(backend, show_now) {
            tracing::warn!("dashboard unavailable: {e:#}");
        }
    });
    if let Err(e) = r {
        tracing::warn!("dashboard thread failed to start: {e}");
    }
}

/// Shows (and focuses) the dashboard window.
pub fn show() {
    match PROXY.get() {
        Some(p) => {
            let _ = p.lock().unwrap().send_event(UiEvent::Show);
        }
        None => tracing::warn!("dashboard is not running"),
    }
}

fn run(backend: Arc<dyn Backend>, show_now: bool) -> Result<()> {
    let event_loop = EventLoopBuilder::<UiEvent>::with_user_event().with_any_thread(true).build();
    let _ = PROXY.set(Mutex::new(event_loop.create_proxy()));
    let window = WindowBuilder::new()
        .with_title("Veylith")
        .with_window_icon(tao::window::Icon::from_rgba(include_bytes!("../assets/icon-64.rgba").to_vec(), 64, 64).ok())
        .with_inner_size(LogicalSize::new(1280.0, 820.0))
        .with_min_inner_size(LogicalSize::new(960.0, 640.0))
        .with_visible(show_now)
        .build(&event_loop)?;

    let proto_backend = Arc::clone(&backend);
    let ipc_proxy = event_loop.create_proxy();
    let webview = WebViewBuilder::new()
        .with_background_color((13, 15, 19, 255))
        .with_custom_protocol("gs".into(), move |_id, req| serve(proto_backend.as_ref(), &req))
        .with_navigation_handler(|url| url.starts_with(ORIGIN) || url.starts_with("gs://"))
        .with_ipc_handler(move |req: Request<String>| {
            let from_app = req.uri().to_string().starts_with(ORIGIN) || req.uri().scheme_str() == Some("gs");
            if !from_app {
                tracing::warn!(uri = %req.uri(), "ignoring IPC from a foreign origin");
                return;
            }
            handle_ipc(Arc::clone(&backend), ipc_proxy.clone(), req.body().clone());
        })
        .with_url("gs://localhost/index.html")
        .build(&window)?;
    tracing::info!("dashboard ready");

    let pin_proxy = event_loop.create_proxy();
    let mut pin: Option<PinWindow> = None;
    let mut pin_gen = 0u64;
    event_loop.run(move |event, target, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(UiEvent::PinShow { pin: code, device, secs }) => {
                pin = None;
                pin_gen += 1;
                match open_pin_window(target, pin_proxy.clone(), &code, &device, secs, pin_gen) {
                    Ok(w) => pin = Some(w),
                    Err(e) => tracing::warn!("pairing window failed: {e:#}"),
                }
            }
            Event::UserEvent(UiEvent::PinDone(ok)) => {
                if let Some(p) = &pin {
                    let _ = p.webview.evaluate_script(&format!("window.__pinDone && window.__pinDone({ok})"));
                    let (g, proxy) = (p.generation, pin_proxy.clone());
                    std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_millis(if ok { 2500 } else { 4000 }));
                        let _ = proxy.send_event(UiEvent::PinCloseIf(g));
                    });
                }
            }
            Event::UserEvent(UiEvent::PinCloseIf(g)) => {
                if pin.as_ref().is_some_and(|p| p.generation == g) {
                    pin = None;
                }
            }
            Event::UserEvent(UiEvent::PinIpc(m)) => match (m.as_str(), &pin) {
                ("drag", Some(p)) => {
                    let _ = p.window.drag_window();
                }
                ("close", _) => pin = None,
                _ => {}
            },
            Event::WindowEvent { window_id, event: WindowEvent::CloseRequested, .. }
                if pin.as_ref().is_some_and(|p| p.window.id() == window_id) =>
            {
                pin = None
            }
            Event::UserEvent(UiEvent::Show) => {
                window.set_visible(true);
                window.set_minimized(false);
                window.set_focus();
                let _ = webview.evaluate_script("window.__gsShown && window.__gsShown()");
            }
            Event::UserEvent(UiEvent::Eval(js)) => {
                let _ = webview.evaluate_script(&js);
            }
            // Closing hides the window; the host keeps running in the tray.
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => window.set_visible(false),
            _ => {}
        }
    })
}

/// Runs one IPC request on a worker thread (file dialogs block; library scans
/// take tens of ms) and posts the reply back to the UI thread.
fn handle_ipc(backend: Arc<dyn Backend>, proxy: EventLoopProxy<UiEvent>, body: String) {
    std::thread::spawn(move || {
        let Ok(msg) = serde_json::from_str::<Value>(&body) else { return };
        let id = msg.get("id").and_then(Value::as_u64).unwrap_or(0);
        let cmd = msg.get("cmd").and_then(Value::as_str).unwrap_or("");
        let args = msg.get("args").cloned().unwrap_or(Value::Null);
        let result = match cmd {
            "pick_file" => Ok(pick_file(args.get("kind").and_then(Value::as_str).unwrap_or(""))),
            _ => backend.command(cmd, &args),
        };
        let (ok, value) = match result {
            Ok(v) => (true, v),
            Err(e) => (false, json!(format!("{e:#}"))),
        };
        let js = format!("window.__gsReply({id},{ok},{value})");
        let _ = proxy.send_event(UiEvent::Eval(js));
    });
}

fn pick_file(kind: &str) -> Value {
    let dialog = rfd::FileDialog::new();
    let dialog = match kind {
        "image" => dialog.set_title("Choose an image").add_filter("Images", &["jpg", "jpeg", "png", "webp"]),
        _ => dialog.set_title("Choose the game's program").add_filter("Programs", &["exe"]),
    };
    match dialog.pick_file() {
        Some(p) => json!(p.to_string_lossy()),
        None => Value::Null,
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn response(status: StatusCode, mime: &str, body: Cow<'static, [u8]>) -> Response<Cow<'static, [u8]>> {
    Response::builder()
        .status(status)
        .header("Content-Type", mime)
        .header(
            "Content-Security-Policy",
            "default-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; script-src 'self' 'unsafe-inline'",
        )
        .body(body)
        .unwrap_or_else(|_| Response::new(Cow::Borrowed(&[])))
}

/// `gs://` handler: the app page and artwork (`/art/<game id>/<kind>`).
fn serve(backend: &dyn Backend, req: &Request<Vec<u8>>) -> Response<Cow<'static, [u8]>> {
    let path = req.uri().path();
    if path == "/" || path == "/index.html" {
        return response(StatusCode::OK, "text/html; charset=utf-8", Cow::Borrowed(INDEX_HTML.as_bytes()));
    }
    if let Some(rest) = path.strip_prefix("/art/") {
        if let Some((id, kind)) = rest.rsplit_once('/') {
            if let Some((mime, bytes)) = backend.artwork(&percent_decode(id), kind) {
                return response(StatusCode::OK, &mime, Cow::Owned(bytes));
            }
        }
    }
    response(StatusCode::NOT_FOUND, "text/plain", Cow::Borrowed(b"not found"))
}

#[cfg(test)]
mod tests {
    use super::percent_decode;

    #[test]
    fn decodes_ids() {
        assert_eq!(percent_decode("steam%3A730"), "steam:730");
        assert_eq!(percent_decode("manual%3Asilent-hill-f"), "manual:silent-hill-f");
        assert_eq!(percent_decode("bad%zz%4"), "bad%zz%4");
        assert_eq!(percent_decode("a%20b"), "a b");
    }
}
