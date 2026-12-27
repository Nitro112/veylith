//! Windows: the app window (a WebView2 page, `client.html`, served from the in-process `vl://`
//! protocol; no socket listens) and, while a game runs, the stream window (Direct3D swap chain,
//! see `stream`). The page talks to Rust through `window.ipc.postMessage` (JSON `{id, cmd, args}`);
//! answers come back as `window.__vlReply(id, ok, value)` and host events as `window.__vlEvent(e)`.
//! Navigation away from the app origin is refused and IPC from other origins ignored (as in the host
//! dashboard, host/src/dashboard.rs).

use std::borrow::Cow;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tao::dpi::LogicalSize;
use tao::event::{DeviceEvent, ElementState, Event, MouseButton, MouseScrollDelta, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget};
use tao::keyboard::KeyCode;
use tao::window::{Fullscreen, Theme, Window, WindowBuilder};
use veylith_session_security::framing::Launch;
use wry::WebViewBuilder;
use wry::http::{Request, Response, StatusCode};

use crate::control::{self, Cmd, Worker};
use crate::discovery;
use crate::store::{self, Hosts, Settings};
use crate::stream::Stream;

const INDEX_HTML: &str = include_str!("client.html");
const ORIGIN: &str = "http://vl.localhost";

enum UiEvent {
    Eval(String),
    OpenStream,
    /// The stream ended (from the stream threads or a host push); text shown in the app.
    StreamEnded(String),
    /// `--quit-after`: stop the game and exit.
    Quit,
    /// The menu's "Back to game": focus the stream window again.
    FocusStream,
    /// CLIENT_STATS from the stream threads, for the control thread.
    ClientStats(veylith_session_security::framing::ClientStats),
}

struct StreamWindow {
    window: Window,
    stream: Stream,
    captured: bool,
    mods: tao::keyboard::ModifiersState,
}

fn icon() -> Option<tao::window::Icon> {
    // Same 64x64 RGBA icon as the host dashboard (tools/branding/make_logo.py).
    tao::window::Icon::from_rgba(include_bytes!("../../../host/assets/icon-64.rgba").to_vec(), 64, 64).ok()
}

/// Test automation (`--auto-launch <game id>`, `--quit-after <seconds>`).
#[derive(Clone, Default)]
pub struct Auto {
    pub launch: Option<String>,
    pub quit_after_s: Option<u64>,
}

pub fn run(auto: Auto) -> Result<()> {
    let event_loop = EventLoopBuilder::<UiEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let window = WindowBuilder::new()
        .with_title("Veylith")
        .with_window_icon(icon())
        .with_theme(Some(Theme::Dark))
        .with_inner_size(LogicalSize::new(1280.0, 800.0))
        .with_min_inner_size(LogicalSize::new(900.0, 600.0))
        .build(&event_loop)?;

    let max = monitor_max(&window);
    tracing::info!(?max, "display");
    let ev = proxy.clone();
    let worker = Arc::new(Worker::start(control::identity()?, max, move |v| {
        if v["type"] == "session" && matches!(v["state"].as_str(), Some("Idle" | "Error")) {
            let msg = v["error"].as_str().unwrap_or("The game was closed on the PC.").to_string();
            let _ = ev.send_event(UiEvent::StreamEnded(msg));
        }
        let _ = ev.send_event(UiEvent::Eval(format!("window.__vlEvent && window.__vlEvent({v})")));
    }));
    let browse: Arc<Mutex<Option<discovery::Browse>>> = Arc::new(Mutex::new(None));

    let art_worker = Arc::clone(&worker);
    let ipc_worker = Arc::clone(&worker);
    let ipc_proxy = proxy.clone();
    let ipc_auto = auto.clone();
    let webview = WebViewBuilder::new()
        .with_background_color((13, 15, 19, 255))
        .with_asynchronous_custom_protocol("vl".into(), move |_id, req, responder| serve(&art_worker, req, responder))
        .with_navigation_handler(|url| url.starts_with(ORIGIN) || url.starts_with("vl://"))
        .with_ipc_handler(move |req: Request<String>| {
            let from_app = req.uri().to_string().starts_with(ORIGIN) || req.uri().scheme_str() == Some("vl");
            if !from_app {
                tracing::warn!(uri = %req.uri(), "ignoring IPC from a foreign origin");
                return;
            }
            handle_ipc(&ipc_worker, &browse, &ipc_proxy, max, &ipc_auto, req.body());
        })
        .with_url("vl://localhost/index.html")
        .build(&window)?;

    let mut stream: Option<StreamWindow> = None;
    let loop_worker = Arc::clone(&worker);
    event_loop.run(move |event, target, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(UiEvent::ClientStats(st)) => loop_worker.send(Cmd::ClientStats(st)),
            Event::UserEvent(UiEvent::Eval(js)) => {
                let _ = webview.evaluate_script(&js);
            }
            Event::UserEvent(UiEvent::OpenStream) => {
                let info = control::STREAM.lock().unwrap().take();
                if let Some(info) = info {
                    match open_stream(target, &info, proxy.clone()) {
                        Ok(s) => {
                            stream = Some(s);
                            if let Some(secs) = auto.quit_after_s {
                                let p = proxy.clone();
                                std::thread::spawn(move || {
                                    std::thread::sleep(std::time::Duration::from_secs(secs));
                                    let _ = p.send_event(UiEvent::Quit);
                                });
                            }
                            let _ = webview.evaluate_script("window.__vlEvent && window.__vlEvent({type:'stream_open'})");
                        }
                        Err(e) => {
                            tracing::warn!("stream window failed: {e:#}");
                            worker.send(Cmd::Stop { reply: Box::new(|_| {}) });
                            let msg = json!(format!("Could not show the stream: {e:#}"));
                            let _ = webview.evaluate_script(&format!("window.__vlEvent && window.__vlEvent({{type:'stream_closed', message:{msg}}})"));
                        }
                    }
                }
            }
            Event::UserEvent(UiEvent::Quit) => {
                stream = None;
                let (tx, rx) = std::sync::mpsc::channel();
                worker.send(Cmd::Stop { reply: Box::new(move |r| { let _ = tx.send(r); }) });
                let r = rx.recv_timeout(std::time::Duration::from_secs(15));
                tracing::info!(?r, "auto test: stopped, exiting");
                *control_flow = ControlFlow::Exit;
            }
            Event::UserEvent(UiEvent::FocusStream) => {
                if let Some(s) = stream.as_mut() {
                    s.window.set_focus();
                    s.set_capture(true);
                }
            }
            Event::UserEvent(UiEvent::StreamEnded(msg)) => {
                if let Some(s) = stream.as_mut() {
                    s.set_capture(false);
                }
                if stream.take().is_some() {
                    window.set_visible(true);
                    window.set_focus();
                    let m = json!(msg);
                    let _ = webview.evaluate_script(&format!("window.__vlEvent && window.__vlEvent({{type:'stream_closed', message:{m}}})"));
                }
            }
            Event::WindowEvent { window_id, event, .. } if stream.as_ref().is_some_and(|s| s.window.id() == window_id) => {
                let s = stream.as_mut().unwrap();
                match event {
                    WindowEvent::CloseRequested => {
                        s.set_capture(false);
                        stream = None;
                        worker.send(Cmd::Stop { reply: Box::new(|_| {}) });
                        window.set_visible(true);
                        window.set_focus();
                        let _ = webview.evaluate_script("window.__vlEvent && window.__vlEvent({type:'stream_closed', message:''})");
                    }
                    WindowEvent::Resized(size) => s.stream.resize(size.width, size.height),
                    WindowEvent::Focused(f) => {
                        s.set_capture(f);
                        if !f {
                            s.stream.release_all();
                        }
                    }
                    WindowEvent::ModifiersChanged(m) => {
                        s.mods = m;
                        // Ctrl+Alt: give the mouse back to this PC (click the stream to capture it again).
                        if m.control_key() && m.alt_key() && s.captured {
                            s.stream.release_all();
                            s.set_capture(false);
                        }
                    }
                    WindowEvent::KeyboardInput { event: k, .. } => {
                        let down = k.state == ElementState::Pressed;
                        // F11 / Alt+Enter: full screen; Ctrl+Alt+Shift+Q: stop the game.
                        // Ctrl+Alt+M: the Veylith menu (back to game, settings, stop) over the stream.
                        if down && k.physical_key == KeyCode::KeyM && s.mods.control_key() && s.mods.alt_key() {
                            s.stream.release_all();
                            s.set_capture(false);
                            window.set_visible(true);
                            window.set_always_on_top(true);
                            window.set_focus();
                            window.set_always_on_top(false);
                            let _ = webview.evaluate_script("window.__vlEvent && window.__vlEvent({type:'menu'})");
                            return;
                        }
                        // Ctrl+Alt+1..9: show that monitor of the PC (Desktop sessions; the page knows the count).
                        let digit = [KeyCode::Digit1, KeyCode::Digit2, KeyCode::Digit3, KeyCode::Digit4, KeyCode::Digit5,
                            KeyCode::Digit6, KeyCode::Digit7, KeyCode::Digit8, KeyCode::Digit9]
                            .iter().position(|c| *c == k.physical_key);
                        if let (true, Some(i)) = (down && s.mods.control_key() && s.mods.alt_key(), digit) {
                            let _ = webview.evaluate_script(&format!("window.__vlEvent && window.__vlEvent({{type:'monitor_key',index:{i}}})"));
                            return;
                        }
                        if down && (k.physical_key == KeyCode::F11) {
                            let fs = s.window.fullscreen().is_none();
                            s.window.set_fullscreen(fs.then_some(Fullscreen::Borderless(None)));
                            return;
                        }
                        if let Some(sc) = k.physical_key.to_scancode() {
                            s.stream.key(scancode_to_protocol(sc), down);
                        }
                    }
                    WindowEvent::MouseInput { state, button, .. } => {
                        if !s.captured {
                            // First click after Ctrl+Alt: take the mouse again (not sent to the game).
                            s.set_capture(true);
                            return;
                        }
                        let b = match button {
                            MouseButton::Left => veylith_protocol::MOUSE_LEFT,
                            MouseButton::Right => veylith_protocol::MOUSE_RIGHT,
                            MouseButton::Middle => veylith_protocol::MOUSE_MIDDLE,
                            MouseButton::Other(4) => veylith_protocol::MOUSE_X1,
                            MouseButton::Other(5) => veylith_protocol::MOUSE_X2,
                            _ => 0,
                        };
                        s.stream.mouse_button(b, state == ElementState::Pressed);
                    }
                    WindowEvent::MouseWheel { delta, .. } => {
                        let (x, y) = match delta {
                            MouseScrollDelta::LineDelta(x, y) => (x * 120.0, y * 120.0),
                            MouseScrollDelta::PixelDelta(p) => (p.x as f32, p.y as f32),
                            _ => (0.0, 0.0),
                        };
                        s.stream.wheel(y as i32, x as i32);
                    }
                    _ => {}
                }
            }
            Event::DeviceEvent { event: DeviceEvent::MouseMotion { delta, .. }, .. } => {
                if let Some(s) = stream.as_ref().filter(|s| s.captured) {
                    s.stream.mouse_move(delta.0 as i32, delta.1 as i32);
                }
            }
            Event::WindowEvent { window_id, event: WindowEvent::CloseRequested, .. } if window_id == window.id() => {
                stream = None;
                worker.send(Cmd::Disconnect);
                *control_flow = ControlFlow::Exit;
            }
            _ => {}
        }
    })
}

impl StreamWindow {
    /// Hides and confines this PC's cursor while the stream window has the focus: mouse motion goes
    /// to the host (Desktop sessions, and games when the host allows keyboard/mouse in games), which
    /// draws its pointer into the stream. Ctrl+Alt gives the mouse back.
    fn set_capture(&mut self, on: bool) {
        self.captured = on;
        let _ = self.window.set_cursor_grab(on);
        self.window.set_cursor_visible(!on);
    }
}

fn open_stream(target: &EventLoopWindowTarget<UiEvent>, info: &control::StreamInfo, proxy: EventLoopProxy<UiEvent>) -> Result<StreamWindow> {
    use tao::platform::windows::WindowExtWindows;
    let settings = Settings::load(&store::data_dir());
    let window = WindowBuilder::new()
        .with_title("Veylith stream")
        .with_window_icon(icon())
        .with_theme(Some(Theme::Dark))
        .with_inner_size(LogicalSize::new(1280.0, 720.0))
        .with_fullscreen(settings.fullscreen.then_some(Fullscreen::Borderless(None)))
        .build(target)?;
    let size = window.inner_size();
    let notice_proxy = proxy.clone();
    let ended = move |msg: String| {
        let _ = proxy.send_event(UiEvent::StreamEnded(msg));
    };
    let learn = info.codec == "hevc" && settings.codec == "auto";
    let notice = {
        let p = notice_proxy;
        // kind "notice" (a toast) or "stats" (the once-a-second line in the playing menu).
        move |kind: &'static str, msg: String| {
            if kind == "client_stats" {
                if let Ok(st) = serde_json::from_str(&msg) {
                    let _ = p.send_event(UiEvent::ClientStats(st));
                }
                return;
            }
            let m = json!(msg);
            let _ = p.send_event(UiEvent::Eval(format!("window.__vlEvent && window.__vlEvent({{type:'{kind}', message:{m}}})")));
        }
    };
    let stream = Stream::start(info, window.hwnd() as isize, (size.width, size.height), settings.audio != "pc", learn, ended, notice)?;
    let mut s = StreamWindow { window, stream, captured: false, mods: Default::default() };
    s.set_capture(true);
    s.window.set_focus();
    Ok(s)
}

/// tao's Windows scancode (0xE0xx for extended keys) → protocol code (set-1 | KEY_EXTENDED).
fn scancode_to_protocol(sc: u32) -> u16 {
    let ext = (sc >> 8) & 0xFF == 0xE0;
    (sc & 0xFF) as u16 | if ext { veylith_protocol::KEY_EXTENDED } else { 0 }
}

/// Largest mode of the monitor the app window is on (HELLO max; LAUNCH "native").
fn monitor_max(window: &Window) -> (u32, u32, u32) {
    let Some(m) = window.current_monitor().or_else(|| window.primary_monitor()) else { return (1920, 1080, 60) };
    let size = m.size();
    let hz = m.video_modes().filter(|v| v.size() == size).map(|v| v.refresh_rate() as u32).max().unwrap_or(60);
    (size.width, size.height, hz.max(30))
}

fn reply_js(id: u64, r: Result<Value>) -> String {
    match r {
        Ok(v) => format!("window.__vlReply({id}, true, {v})"),
        Err(e) => format!("window.__vlReply({id}, false, {})", json!(format!("{e:#}"))),
    }
}

fn handle_ipc(
    worker: &Arc<Worker>,
    browse: &Arc<Mutex<Option<discovery::Browse>>>,
    proxy: &EventLoopProxy<UiEvent>,
    max: (u32, u32, u32),
    auto: &Auto,
    body: &str,
) {
    let Ok(msg) = serde_json::from_str::<Value>(body) else { return };
    let id = msg["id"].as_u64().unwrap_or(0);
    let cmd = msg["cmd"].as_str().unwrap_or("").to_string();
    let args = msg["args"].clone();
    let p = proxy.clone();
    let reply: control::Reply = Box::new(move |r| {
        let _ = p.send_event(UiEvent::Eval(reply_js(id, r)));
    });
    let dir = store::data_dir();
    let s = |k: &str| args[k].as_str().unwrap_or("").to_string();
    match cmd.as_str() {
        "init" => {
            let hosts = Hosts::load(&dir);
            let mut known = hosts.hosts.clone();
            known.sort_by(|a, b| b.last_used.cmp(&a.last_used));
            reply(Ok(json!({
                "hosts": known,
                "settings": Settings::load(&dir),
                "display": { "width": max.0, "height": max.1, "hz": max.2 },
                "version": env!("CARGO_PKG_VERSION"),
                "auto_launch": auto.launch,
                "auto_h264_reason": crate::stream::auto_reason(&Settings::load(&dir)),
            })))
        }
        "discover" => {
            let mut b = browse.lock().unwrap();
            if b.is_none() {
                match discovery::Browse::start() {
                    Ok(x) => *b = Some(x),
                    Err(e) => tracing::warn!("LAN discovery unavailable: {e:#}"),
                }
            }
            reply(Ok(json!({ "found": discovery::found() })))
        }
        "connect" => worker.send(Cmd::Connect { addr: s("addr"), reply }),
        "pair" => worker.send(Cmd::Pair { pin: s("pin"), reply }),
        "library" => worker.send(Cmd::Library { reply }),
        "launch" => {
            let settings = Settings::load(&dir);
            let (width, height) = settings.stream_size((max.0, max.1));
            let launch = Launch {
                game_id: s("id"),
                width,
                height,
                fps: settings.fps.min(max.2.max(60)),
                bitrate_kbps: settings.bitrate_mbps * 1000,
                audio: settings.audio.clone(),
                adaptive_bitrate: settings.auto_bitrate,
            };
            let p = proxy.clone();
            worker.send(Cmd::Launch {
                launch,
                reply: Box::new(move |r| {
                    if r.is_ok() {
                        let _ = p.send_event(UiEvent::OpenStream);
                    }
                    reply(r)
                }),
            })
        }
        "stop" => worker.send(Cmd::Stop { reply }),
        "monitor" => worker.send(Cmd::Adjust {
            adjust: veylith_session_security::framing::Adjust {
                bitrate_kbps: None,
                audio: None,
                monitor: Some(args.get("index").and_then(Value::as_u64).unwrap_or(0).min(255) as u8),
            },
            reply,
        }),
        "power" => worker.send(Cmd::Power { action: s("action"), reply }),
        "focus_stream" => {
            let _ = proxy.send_event(UiEvent::FocusStream);
            reply(Ok(json!({})))
        }
        "disconnect" => {
            worker.send(Cmd::Disconnect);
            reply(Ok(json!({})))
        }
        "settings_set" => reply((|| {
            let mut s: Settings = serde_json::from_value(args.clone())?;
            // Learned during a session (the page may hold an older copy).
            let old = Settings::load(&dir);
            s.auto_h264 |= old.auto_h264;
            s.save(&dir)?;
            // Bitrate and sound route also change a running game (ADJUST); the rest waits for the next launch.
            if s.bitrate_mbps != old.bitrate_mbps || s.audio != old.audio {
                worker.send(Cmd::Adjust {
                    adjust: veylith_session_security::framing::Adjust {
                        bitrate_kbps: Some(s.bitrate_mbps * 1000),
                        audio: Some(s.audio.clone()),
                        monitor: None,
                    },
                    reply: Box::new(|r| {
                        if let Err(e) = r {
                            tracing::warn!("ADJUST failed: {e}");
                        }
                    }),
                });
            }
            Ok(json!({}))
        })()),
        "wake" => reply((|| {
            let h = Hosts::load(&dir);
            let k = h.by_fingerprint(&s("fingerprint")).context("unknown PC")?;
            let mac = k.mac.clone().context("this PC's network address is not known yet: connect to it once while it is on")?;
            crate::wol::wake(&mac, k.addr.parse().ok())?;
            Ok(json!({}))
        })()),
        "forget_host" => reply((|| {
            let mut h = Hosts::load(&dir);
            let fp = s("fingerprint");
            h.hosts.retain(|x| x.fingerprint != fp);
            h.save(&dir)?;
            Ok(json!({}))
        })()),
        other => reply(Err(anyhow::anyhow!("unknown command {other}"))),
    }
}

fn response(status: StatusCode, mime: &str, body: Cow<'static, [u8]>) -> Response<Cow<'static, [u8]>> {
    Response::builder().status(status).header("Content-Type", mime).body(body).unwrap()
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

/// `vl://` handler: the page, and artwork (`/art/<id>/<kind>?v=<art_rev>`) from the disk cache or
/// fetched from the host.
fn serve(worker: &Arc<Worker>, req: Request<Vec<u8>>, responder: wry::RequestAsyncResponder) {
    let path = req.uri().path().to_string();
    if path == "/" || path == "/index.html" {
        return responder.respond(response(StatusCode::OK, "text/html; charset=utf-8", Cow::Borrowed(INDEX_HTML.as_bytes())));
    }
    let Some((id, kind)) = path.strip_prefix("/art/").and_then(|r| r.rsplit_once('/')) else {
        return responder.respond(response(StatusCode::NOT_FOUND, "text/plain", Cow::Borrowed(b"not found")));
    };
    let (id, kind) = (percent_decode(id), kind.to_string());
    let rev = req.uri().query().and_then(|q| q.split('&').find_map(|kv| kv.strip_prefix("v="))).unwrap_or("").to_string();
    let file = store::art_path(&store::data_dir(), &id, &rev, &kind);
    if let Ok(bytes) = std::fs::read(&file) {
        return responder.respond(response(StatusCode::OK, sniff(&bytes), Cow::Owned(bytes)));
    }
    worker.send(Cmd::Artwork {
        id,
        kind,
        reply: Box::new(move |r| match r {
            Some((mime, bytes)) => {
                if let Some(d) = file.parent() {
                    let _ = std::fs::create_dir_all(d);
                }
                let _ = std::fs::write(&file, &bytes);
                responder.respond(response(StatusCode::OK, &mime, Cow::Owned(bytes)))
            }
            None => responder.respond(response(StatusCode::NOT_FOUND, "text/plain", Cow::Borrowed(b"no artwork"))),
        }),
    });
}

fn sniff(b: &[u8]) -> &'static str {
    if b.starts_with(&[0x89, b'P', b'N', b'G']) {
        "image/png"
    } else if b.starts_with(&[0xFF, 0xD8]) {
        "image/jpeg"
    } else if b.len() > 12 && &b[8..12] == b"WEBP" {
        "image/webp"
    } else {
        "application/octet-stream"
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn scancodes() {
        assert_eq!(super::scancode_to_protocol(0x1E), 0x1E);
        assert_eq!(super::scancode_to_protocol(0xE04B), 0x4B | veylith_protocol::KEY_EXTENDED);
    }
}
