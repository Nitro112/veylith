//! The control connection to a host (PROTOCOL.md v1: TLS 1.3 with client certificates, PIN pairing
//! on first use, then the pinned host fingerprint). One worker thread owns the connection; the UI
//! sends it [`Cmd`]s and gets answers through callbacks. Session state pushes from the host are
//! collected while waiting for answers and between keep-alive PINGs, and reported as events.

use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use veylith_session_security::framing::{
    ArtworkKind, ArtworkRequest, ControlMessage as M, Envelope, Hello, Launch, PairRequest, Ping, Sender as Side, SessionState,
    read_message, write_message,
};
use veylith_session_security::pairing::{ClientPairing, Pin, Step};
use veylith_session_security::{Fingerprint, Identity, tls};

use crate::store::{Hosts, data_dir};

pub type Reply = Box<dyn FnOnce(Result<Value>) + Send>;
pub type ArtReply = Box<dyn FnOnce(Option<(String, Vec<u8>)>) + Send>;

pub enum Cmd {
    Connect { addr: String, reply: Reply },
    Pair { pin: String, reply: Reply },
    Library { reply: Reply },
    Artwork { id: String, kind: String, reply: ArtReply },
    Launch { launch: Launch, reply: Reply },
    Stop { reply: Reply },
    /// New bitrate / sound route / monitor for the running session (ignored without one).
    Adjust { adjust: veylith_session_security::framing::Adjust, reply: Reply },
    /// POWER: "shutdown", "restart" or "sleep" (the host must allow it).
    Power { action: String, reply: Reply },
    /// CLIENT_STATS for the running session (no reply; dropped if the host does not list the feature).
    ClientStats(veylith_session_security::framing::ClientStats),
    Disconnect,
}

/// What a started session needs for the media stream.
#[derive(Debug, Clone)]
pub struct StreamInfo {
    pub host: SocketAddr,
    pub session_id: u32,
    pub key_b64: String,
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    #[allow(dead_code)]
    pub game_id: String,
}

struct Conn {
    s: tls::ClientStream,
    next_id: u64,
    fp: Fingerprint,
    addr: SocketAddr,
    host_name: String,
    /// Waiting for the PIN (pairing accepted by the host).
    pairing: bool,
    /// HELLO_OK listed "client_stats".
    client_stats: bool,
}

pub struct Worker {
    tx: Sender<Cmd>,
}

impl Worker {
    /// `events` receives host pushes as JSON (`{"type":"session", ...}`, `{"type":"disconnected"}`).
    /// `max` = this PC's largest display mode (HELLO).
    pub fn start(identity: Identity, max: (u32, u32, u32), events: impl Fn(Value) + Send + 'static) -> Self {
        let (tx, rx) = channel();
        std::thread::Builder::new()
            .name("control".into())
            .spawn(move || run(identity, max, rx, events))
            .expect("spawning control thread");
        Self { tx }
    }

    pub fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
    }
}

fn run(identity: Identity, max: (u32, u32, u32), rx: Receiver<Cmd>, events: impl Fn(Value)) {
    let mut conn: Option<Conn> = None;
    let mut streaming = false;
    loop {
        let wait = if streaming { Duration::from_secs(1) } else { Duration::from_secs(5) };
        let cmd = match rx.recv_timeout(wait) {
            Ok(c) => c,
            Err(RecvTimeoutError::Timeout) => {
                // Keep-alive; also picks up session pushes (game exited, error).
                if let Some(c) = conn.as_mut().filter(|c| !c.pairing) {
                    if let Err(e) = request(c, M::Ping(Ping { t: 0 }), &events, &mut streaming) {
                        tracing::warn!("control connection lost: {e:#}");
                        conn = None;
                        streaming = false;
                        events(json!({ "type": "disconnected", "error": format!("{e:#}") }));
                    }
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => return,
        };
        match cmd {
            Cmd::Connect { addr, reply } => {
                conn = None;
                streaming = false;
                let r = connect(&identity, &addr, max);
                reply(r.map(|(c, v)| {
                    conn = Some(c);
                    v
                }));
            }
            Cmd::Pair { pin, reply } => reply(match conn.as_mut().filter(|c| c.pairing) {
                Some(c) => pair(&identity, c, &pin, max),
                None => Err(anyhow::anyhow!("not waiting for a PIN; connect again")),
            }),
            Cmd::Library { reply } => reply(with(&mut conn, |c| match request(c, M::LibraryRequest, &events, &mut streaming)? {
                M::Library(l) => Ok(serde_json::to_value(l)?),
                other => bail!("unexpected answer {}", other.type_name()),
            })),
            Cmd::Artwork { id, kind, reply } => {
                let kind_e = match kind.as_str() {
                    "cover" => ArtworkKind::Cover,
                    "hero" => ArtworkKind::Hero,
                    "logo" => ArtworkKind::Logo,
                    _ => ArtworkKind::Header,
                };
                let r = with(&mut conn, |c| match request(c, M::ArtworkRequest(ArtworkRequest { game_id: id.clone(), kind: kind_e }), &events, &mut streaming)? {
                    M::Artwork(a) => {
                        use base64::Engine;
                        Ok((a.mime, base64::engine::general_purpose::STANDARD.decode(a.data_b64)?))
                    }
                    other => bail!("unexpected answer {}", other.type_name()),
                });
                reply(r.ok());
            }
            Cmd::Launch { launch, reply } => {
                let r = with(&mut conn, |c| start_session(c, launch, &events));
                streaming = r.is_ok();
                reply(r);
            }
            Cmd::Stop { reply } => {
                let r = with(&mut conn, |c| stop(c, &events));
                streaming = false;
                reply(r);
            }
            Cmd::Adjust { adjust, reply } => {
                if streaming {
                    reply(with(&mut conn, |c| {
                        let mut s = true;
                        request(c, M::Adjust(adjust), &events, &mut s)?;
                        Ok(json!({}))
                    }));
                } else {
                    reply(Ok(json!({})));
                }
            }
            Cmd::ClientStats(st) => {
                if let Some(c) = conn.as_mut().filter(|c| streaming && c.client_stats) {
                    let _ = write_message(&mut c.s, &Envelope::new(None, M::ClientStats(st)));
                }
            }
            Cmd::Power { action, reply } => {
                let r = with(&mut conn, |c| {
                    let mut s = streaming;
                    request(c, M::Power(veylith_session_security::framing::Power { action }), &events, &mut s)?;
                    Ok(json!({}))
                });
                if r.is_ok() {
                    conn = None;
                    streaming = false;
                }
                reply(r);
            }
            Cmd::Disconnect => {
                conn = None;
                streaming = false;
            }
        }
    }
}

fn with<T>(conn: &mut Option<Conn>, f: impl FnOnce(&mut Conn) -> Result<T>) -> Result<T> {
    let c = conn.as_mut().filter(|c| !c.pairing).context("not connected to a host")?;
    let r = f(c);
    if let Err(e) = &r {
        // An I/O error leaves the TLS stream unusable; the UI reconnects.
        if e.downcast_ref::<std::io::Error>().is_some() || e.chain().any(|c| c.is::<std::io::Error>()) {
            *conn = None;
        }
    }
    r
}

/// Sends a request and returns its answer; pushes that arrive first are reported.
fn request(c: &mut Conn, m: M, events: &impl Fn(Value), streaming: &mut bool) -> Result<M> {
    c.next_id += 1;
    let id = c.next_id;
    write_message(&mut c.s, &Envelope::new(Some(id), m))?;
    loop {
        let env = read_message(&mut c.s, Side::Host)?;
        if env.id == Some(id) {
            if let M::Error(e) = env.message {
                bail!("{} ({})", e.message, e.code);
            }
            return Ok(env.message);
        }
        if let M::Session(s) = &env.message {
            if matches!(s.state, SessionState::Idle | SessionState::Error) {
                *streaming = false;
            }
            events(json!({ "type": "session", "state": s.state, "error": s.error, "monitors": s.monitors, "monitor": s.monitor }));
        }
    }
}

fn connect(identity: &Identity, addr: &str, max: (u32, u32, u32)) -> Result<(Conn, Value)> {
    let sa = with_default_port(addr)?;
    let tcp = TcpStream::connect_timeout(&sa, Duration::from_secs(5)).with_context(|| format!("could not reach {sa}"))?;
    tcp.set_read_timeout(Some(Duration::from_secs(30)))?;
    tcp.set_nodelay(true)?;
    let cfg = tls::client_config(identity)?;
    let s = tls::connect(&cfg, tcp).context("secure connection failed")?;
    let fp = tls::peer_fingerprint(&s.conn).context("the host sent no certificate")?;
    let mut c = Conn { s, next_id: 0, fp, addr: sa, host_name: String::new(), pairing: false, client_stats: false };
    let hosts = Hosts::load(&data_dir());
    if hosts.by_fingerprint(&fp.to_hex()).is_some() {
        let v = hello(&mut c, max)?;
        return Ok((c, v));
    }
    // Not paired with this host: ask it to show a PIN.
    let name = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows PC".into());
    c.next_id += 1;
    write_message(&mut c.s, &Envelope::new(Some(c.next_id), M::PairRequest(PairRequest { name })))?;
    let env = read_message(&mut c.s, Side::Host)?;
    match env.message {
        M::PairAccepted(a) => {
            c.pairing = true;
            c.s.sock.set_read_timeout(Some(Duration::from_secs(150)))?;
            Ok((c, json!({ "state": "pin", "expires_in_s": a.expires_in_s, "fingerprint": fp.short() })))
        }
        M::Error(e) => bail!("{} ({})", e.message, e.code),
        other => bail!("unexpected answer {}", other.type_name()),
    }
}

fn pair(identity: &Identity, c: &mut Conn, pin: &str, max: (u32, u32, u32)) -> Result<Value> {
    let pin = Pin::parse(pin.trim()).context("the PIN has 6 digits")?;
    let mut p = ClientPairing::new(identity.fingerprint(), c.fp, pin);
    write_message(&mut c.s, &Envelope::new(None, p.start()?))?;
    loop {
        let m = read_message(&mut c.s, Side::Host)?.message;
        match p.handle(&m) {
            Ok(Step::Send(out)) => write_message(&mut c.s, &Envelope::new(None, out))?,
            Ok(Step::Done) => break,
            Err(e) => {
                c.pairing = false;
                bail!("pairing failed: {e}. The PIN is now invalid; connect again for a new one.");
            }
        }
    }
    c.pairing = false;
    c.s.sock.set_read_timeout(Some(Duration::from_secs(30)))?;
    // Pinned from now on.
    let mut hosts = Hosts::load(&data_dir());
    hosts.remember("", &c.addr.to_string(), &c.fp.to_hex());
    hosts.save(&data_dir())?;
    hello(c, max)
}

fn hello(c: &mut Conn, max: (u32, u32, u32)) -> Result<Value> {
    let client_name = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows PC".into());
    c.next_id += 1;
    write_message(
        &mut c.s,
        &Envelope::new(
            Some(c.next_id),
            M::Hello(Hello {
                client_name,
                codecs: crate::stream::hello_codecs(&crate::store::Settings::load(&data_dir())),
                max_width: max.0,
                max_height: max.1,
                max_fps: max.2,
                audio: vec!["pcm".into(), "opus".into()],
                features: vec![veylith_session_security::framing::FEATURE_FEC.into()],
            }),
        ),
    )?;
    let env = read_message(&mut c.s, Side::Host)?;
    let M::HelloOk(ok) = env.message else {
        if let M::Error(e) = env.message {
            bail!("{} ({})", e.message, e.code);
        }
        bail!("unexpected answer to HELLO");
    };
    c.host_name = ok.host_name.clone();
    c.client_stats = ok.features.iter().any(|f| f == veylith_session_security::framing::FEATURE_CLIENT_STATS);
    let dir = data_dir();
    let mut hosts = Hosts::load(&dir);
    hosts.remember(&ok.host_name, &c.addr.to_string(), &c.fp.to_hex());
    if let (Some(mac), Some(h)) = (ok.mac.clone(), hosts.hosts.iter_mut().find(|h| h.fingerprint == c.fp.to_hex())) {
        h.mac = Some(mac);
    }
    hosts.save(&dir)?;
    Ok(json!({ "state": "ready", "host_name": ok.host_name, "addr": c.addr.to_string(), "fingerprint": c.fp.to_hex() }))
}

/// LAUNCH, then wait (up to 5.5 min, as the host may wait for a game) for Streaming.
fn start_session(c: &mut Conn, launch: Launch, events: &impl Fn(Value)) -> Result<Value> {
    let game_id = launch.game_id.clone();
    let mut streaming = true;
    let M::Session(s) = request(c, M::Launch(launch), events, &mut streaming)? else { bail!("unexpected answer to LAUNCH") };
    let info = StreamInfo {
        host: SocketAddr::new(c.addr.ip(), s.media_port.context("no media port")?),
        session_id: s.session_id.context("no session id")?,
        key_b64: s.key_b64.clone().context("no session key")?,
        codec: s.codec.clone().unwrap_or_else(|| "h264".into()),
        width: s.width.unwrap_or(1920),
        height: s.height.unwrap_or(1080),
        fps: s.fps.unwrap_or(60),
        game_id,
    };
    events(json!({ "type": "session", "state": s.state, "monitors": s.monitors, "monitor": s.monitor }));
    // Desktop sessions: monitor count and the one streamed (ADJUST monitor switches it).
    let mut info_monitors = (s.monitors, s.monitor);
    c.s.sock.set_read_timeout(Some(Duration::from_secs(330)))?;
    let t = Instant::now();
    let mut state = s.state;
    let mut info = info;
    while state != SessionState::Streaming {
        let m = read_message(&mut c.s, Side::Host)?.message;
        if let M::Session(s) = m {
            events(json!({ "type": "session", "state": s.state, "error": s.error, "monitors": s.monitors, "monitor": s.monitor }));
            if s.monitors.is_some() {
                info_monitors = (s.monitors, s.monitor);
            }
            // The host reports the real stream size once its display is up (it may differ from the
            // requested size when the virtual display does not offer that mode).
            if let (Some(w), Some(h)) = (s.width, s.height) {
                info.width = w;
                info.height = h;
            }
            state = s.state;
            if matches!(state, SessionState::Idle | SessionState::Error) {
                c.s.sock.set_read_timeout(Some(Duration::from_secs(30)))?;
                bail!("{}", s.error.unwrap_or_else(|| "the game did not start".into()));
            }
        }
    }
    c.s.sock.set_read_timeout(Some(Duration::from_secs(30)))?;
    tracing::info!(after_ms = t.elapsed().as_millis() as u64, ?info, "session streaming");
    STREAM.lock().unwrap().replace(info.clone());
    Ok(json!({ "codec": info.codec, "width": info.width, "height": info.height, "fps": info.fps,
        "monitors": info_monitors.0, "monitor": info_monitors.1 }))
}

/// The session started by the last successful LAUNCH (taken by the UI to open the stream).
pub static STREAM: std::sync::Mutex<Option<StreamInfo>> = std::sync::Mutex::new(None);

fn stop(c: &mut Conn, events: &impl Fn(Value)) -> Result<Value> {
    let mut s = true;
    request(c, M::Stop, events, &mut s)?;
    Ok(json!({}))
}

fn with_default_port(addr: &str) -> Result<SocketAddr> {
    let a = addr.trim();
    let with_port = if a.contains(':') { a.to_string() } else { format!("{a}:{}", veylith_protocol::DEFAULT_PORT) };
    with_port.to_socket_addrs()?.find(|s| s.is_ipv4()).with_context(|| format!("unknown address {a}"))
}

/// Identity of this PC (created on first start).
pub fn identity() -> Result<Identity> {
    let dir: PathBuf = data_dir().join("identity");
    let name = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Veylith PC client".into());
    Ok(Identity::load_or_create(&dir, &format!("Veylith client {name}"))?)
}

/// `veylith pair <addr> [--pin-file <file>]`: pairs from the command line (the PIN is read from the
/// file once it is non-empty, else from stdin). For setups without a mouse and for tests.
pub fn pair_cli(addr: &str, pin_file: Option<&std::path::Path>) -> Result<()> {
    let identity = identity()?;
    let max = (3840, 2160, 240);
    let (mut c, v) = connect(&identity, addr, max)?;
    if v["state"] == "ready" {
        println!("already paired with {}", v["host_name"]);
        return Ok(());
    }
    println!("the PC shows a PIN (valid {} s)", v["expires_in_s"]);
    let pin = match pin_file {
        Some(p) => {
            let start = Instant::now();
            loop {
                if let Ok(t) = std::fs::read_to_string(p) {
                    if !t.trim().is_empty() {
                        break t;
                    }
                }
                if start.elapsed() > Duration::from_secs(120) {
                    bail!("no PIN within 120 s");
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
        None => {
            let mut t = String::new();
            std::io::stdin().read_line(&mut t)?;
            t
        }
    };
    let v = pair(&identity, &mut c, pin.trim(), max)?;
    println!("paired with {}", v["host_name"]);
    Ok(())
}
