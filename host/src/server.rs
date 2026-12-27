//! `veylith-host serve`: the production host (PROTOCOL.md "Production session
//! protocol v1", SECURITY.md).
//!
//! * Control: TLS 1.3 over TCP (default port 48100), mutual certificate
//!   authentication; clients are authorised by the fingerprint stored at
//!   pairing time (`paired.json`). Unpaired clients may only pair.
//! * Pairing: the PIN is shown in this console; the TV user types it.
//! * Library: Steam + `library.json` entries + the built-in test pattern;
//!   only library ids can be launched, never paths or commands.
//! * Session manager: one session at a time. `LAUNCH` creates the virtual
//!   display, starts the game on it and streams sealed media (AES-128-GCM,
//!   per-session key) on UDP port 48100; `STOP`, game exit, revocation or
//!   2 minutes without a media client end it and clean up (game closed,
//!   display removed, layout restored).

use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use base64::Engine as _;
use veylith_display::DisplayMode;
use veylith_encoder::Codec;
use veylith_game_library::{Game, LibraryConfig};
use veylith_session_security::devices::PairedDevices;
use veylith_session_security::framing::{
    ArtworkKind, ArtworkRequest, ControlMessage as M, Envelope, ErrorReply, GameInfo, Hello, HelloOk, Launch,
    Library, MAX_FRAME_LEN, PairAccepted, PairFailed, PairOk, Pong, Sender, Session, SessionState, SpeedTest, write_message,
};
use veylith_session_security::media::{SessionKey, random_session_id};
use veylith_session_security::pairing::{HostPairing, PinManager, ROUNDS, Step};
use veylith_session_security::{Fingerprint, Identity, rustls, tls};
use tracing::{info, warn};

use veylith_session_security::media_link::{MediaLink, Role};
use crate::stream::{self, CodecChoice, Control, Event};
use crate::testbed::App;

pub const TEST_PATTERN_ID: &str = "builtin:test-pattern";
/// The host's own desktop (primary monitor), listed only with [`HostSettings::desktop_in_library`].
pub const DESKTOP_ID: &str = "builtin:desktop";
/// Artwork larger than this is refused (base64 must fit one 1 MiB frame).
const MAX_ARTWORK_BYTES: u64 = 700 * 1024;
/// A control connection without any traffic for this long is closed
/// (clients PING every few seconds).
const CONTROL_IDLE: Duration = Duration::from_secs(30);
/// A session without a media client for this long ends.
const SESSION_IDLE: Duration = Duration::from_secs(120);
/// A stop request older than this whose session still exists is treated as stuck.
const STUCK_STOP: Duration = Duration::from_secs(20);

pub struct Options {
    pub bind: SocketAddr,
    pub data_dir: PathBuf,
    pub steam_root: Option<PathBuf>,
    /// Overrides the saved setting for this run.
    pub codec: Option<CodecChoice>,
    /// Show the PIN in a topmost dialog (off for automated tests).
    pub pin_dialog: bool,
    /// Media send pacing in Mbit/s (0 = off); keep below the slowest link.
    /// Overrides the saved setting for this run.
    pub pace_mbps: Option<f64>,
    /// Notification-area icon with status and Quit (`--tray`).
    pub tray: bool,
    /// Open the dashboard window at start (`--dashboard`).
    pub dashboard: bool,
}

/// User settings (dashboard), stored in `settings.json` in the data dir.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct HostSettings {
    /// "auto" | "h264" | "hevc"
    pub codec: String,
    /// Media send pacing in Mbit/s (0 = off).
    pub pace_mbps: f64,
    /// Upper bound for the bitrate a client may request (kbit/s).
    pub max_bitrate_kbps: u32,
    /// List "Desktop" (stream the primary monitor) in the library. Off by
    /// default: it shows everything on the PC's screen (SECURITY.md).
    pub desktop_in_library: bool,
    /// Accept keyboard and mouse from clients in game sessions too (always in Desktop sessions).
    /// On by default: PC clients need them; the mouse is kept on the game's display (SECURITY.md).
    pub game_input: bool,
    /// Let paired devices shut down, restart or sleep this PC (POWER). Off by default; opt-in in the
    /// dashboard (SECURITY.md).
    #[serde(default)]
    pub remote_power: bool,
    /// Video error correction: parity datagrams as a percentage of each frame's fragments (0 = off),
    /// sent only to clients that list "fec" in HELLO (PROTOCOL.md VIDEO_FEC).
    pub fec_percent: u32,
    /// "pcm" (default, uncompressed, ~1.5 Mbit/s) or "opus" (for clients that list it in HELLO `audio`).
    /// PCM is the default since the TV app 0.3.6 decoded Opus on its network thread and fell ~0.6 s behind
    /// at 30 Mbit/s video (measured).
    pub audio_codec: String,
    /// "grid" (encode slots on a fixed 1/fps grid) or "event" (encode each new frame as it arrives, at most
    /// about the session rate). See pacer.rs.
    pub frame_pacing: String,
}

impl Default for HostSettings {
    fn default() -> Self {
        Self {
            codec: "auto".into(),
            pace_mbps: veylith_session_security::media_link::DEFAULT_PACE_MBPS,
            max_bitrate_kbps: 80_000,
            desktop_in_library: false,
            game_input: true,
            remote_power: false,
            fec_percent: 10,
            audio_codec: "pcm".into(),
            frame_pacing: "grid".into(),
        }
    }
}

impl HostSettings {
    fn load(path: &std::path::Path) -> Self {
        std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }

    fn save(&self, path: &std::path::Path) -> std::io::Result<()> {
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?)?;
        std::fs::rename(tmp, path)
    }

    fn codec_choice(&self) -> CodecChoice {
        match self.codec.as_str() {
            "h264" => CodecChoice::Fixed(Codec::H264),
            "hevc" => CodecChoice::Fixed(Codec::Hevc),
            _ => CodecChoice::Auto,
        }
    }
}

/// Pairing attempt shown in the dashboard while it runs.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PendingPin {
    pub pin: String,
    pub device: String,
}

pub fn data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Veylith")
}

pub fn default_steam_root() -> Option<PathBuf> {
    let p = PathBuf::from(r"C:\Program Files (x86)\Steam");
    p.join("steamapps").is_dir().then_some(p)
}

/// Paired-device store that follows edits made by `veylith-host devices`
/// while the server runs (revocation takes effect within seconds).
struct DeviceStore {
    path: PathBuf,
    devices: PairedDevices,
    modified: Option<SystemTime>,
}

impl DeviceStore {
    fn open(path: PathBuf) -> Result<Self> {
        let devices = PairedDevices::load(&path).with_context(|| format!("loading {}", path.display()))?;
        let modified = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        Ok(Self { path, devices, modified })
    }

    fn refresh(&mut self) {
        let m = std::fs::metadata(&self.path).and_then(|m| m.modified()).ok();
        if m != self.modified {
            match PairedDevices::load(&self.path) {
                Ok(d) => {
                    self.devices = d;
                    self.modified = m;
                }
                Err(e) => warn!("keeping previous paired devices; reload failed: {e}"),
            }
        }
    }

    fn contains(&mut self, fp: &Fingerprint) -> bool {
        self.refresh();
        self.devices.contains(fp)
    }

    fn name(&mut self, fp: &Fingerprint) -> Option<String> {
        self.refresh();
        self.devices.get(fp).map(|d| d.name.clone())
    }

    fn remove(&mut self, fp: &Fingerprint) -> Result<bool> {
        self.refresh();
        let r = self.devices.remove(fp)?;
        self.modified = std::fs::metadata(&self.path).and_then(|m| m.modified()).ok();
        Ok(r)
    }

    fn add(&mut self, fp: Fingerprint, name: &str) -> Result<()> {
        self.refresh();
        self.devices.add(fp, name)?;
        self.modified = std::fs::metadata(&self.path).and_then(|m| m.modified()).ok();
        Ok(())
    }
}

struct ActiveSession {
    owner: Fingerprint,
    game_id: String,
    title: String,
    info: Session,
    stop: Arc<AtomicBool>,
    live: Arc<Mutex<stream::LiveStats>>,
    /// In-session changes (ADJUST) for the streaming loop.
    adjust: Arc<Mutex<Option<stream::Adjust>>>,
    device_name: String,
    started: Instant,
    /// When STOP was first requested (a session stuck in teardown is force-cleared after STUCK_STOP).
    stop_requested_at: Option<Instant>,
    /// Latest CLIENT_STATS from the owner, when it arrived, and when stats were last logged.
    client_stats: Option<(Instant, veylith_session_security::framing::ClientStats)>,
    client_stats_logged: Option<Instant>,
}

struct Host {
    identity: Identity,
    tls: Arc<rustls::ServerConfig>,
    host_name: String,
    media_ip: IpAddr,
    media_port: u16,
    settings: Mutex<HostSettings>,
    settings_path: PathBuf,
    pending_pin: Mutex<Option<PendingPin>>,
    steam_root: Option<PathBuf>,
    library_config: PathBuf,
    pins: Mutex<PinManager>,
    devices: Mutex<DeviceStore>,
    session: Mutex<Option<ActiveSession>>,
    /// Control connections to notify of session state: (conn id, owner, tx).
    listeners: Mutex<Vec<(u64, Fingerprint, mpsc::Sender<Session>)>>,
    next_conn: AtomicU64,
    pin_dialog: bool,
}

pub fn run(opts: &Options) -> Result<()> {
    std::fs::create_dir_all(&opts.data_dir)?;
    let identity = Identity::load_or_create(&opts.data_dir.join("identity"), "Veylith host")
        .context("loading host identity")?;
    let devices = DeviceStore::open(opts.data_dir.join("paired.json"))?;
    let host_name = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Veylith host".into());
    let settings_path = opts.data_dir.join("settings.json");
    let mut settings = HostSettings::load(&settings_path);
    if let Some(c) = opts.codec {
        settings.codec = match c {
            CodecChoice::Auto => "auto".into(),
            CodecChoice::Fixed(Codec::H264) => "h264".into(),
            CodecChoice::Fixed(Codec::Hevc) => "hevc".into(),
        };
    }
    if let Some(p) = opts.pace_mbps {
        settings.pace_mbps = p;
    }
    let host = Arc::new(Host {
        tls: tls::server_config(&identity)?,
        identity,
        host_name,
        media_ip: opts.bind.ip(),
        media_port: opts.bind.port(),
        settings: Mutex::new(settings),
        settings_path,
        pending_pin: Mutex::new(None),
        steam_root: opts.steam_root.clone(),
        library_config: opts.data_dir.join("library.json"),
        pins: Mutex::new(PinManager::new()),
        devices: Mutex::new(devices),
        session: Mutex::new(None),
        listeners: Mutex::new(Vec::new()),
        next_conn: AtomicU64::new(1),
        pin_dialog: opts.pin_dialog,
    });
    let listener = TcpListener::bind(opts.bind).with_context(|| format!("binding {}", opts.bind))?;
    crate::tray::set_status("Idle");
    if opts.tray || opts.dashboard {
        let backend: Arc<dyn crate::dashboard::Backend> = host.clone();
        crate::dashboard::start(backend, opts.dashboard);
    }
    let tray = opts.tray.then(crate::tray::start);
    listener.set_nonblocking(true)?;
    let _advert = match crate::discovery::Advertisement::start(
        &host.host_name,
        opts.bind.ip(),
        opts.bind.port(),
        &host.identity.fingerprint().to_hex(),
    ) {
        Ok(a) => Some(a),
        Err(e) => {
            warn!("LAN discovery unavailable (clients can still connect by IP): {e:#}");
            None
        }
    };
    // A host that ended during a client-only sound session may have left the PC's output muted.
    let n = veylith_audio::session_mute::EndpointMute::recover(&crate::platform::audio_mute_marker());
    if n > 0 {
        warn!(n, "unmuted the PC's output device left muted by an earlier session");
    }
    let games = host.library();
    info!(
        bind = %opts.bind,
        fingerprint = %host.identity.fingerprint().short(),
        games = games.len(),
        paired_devices = host.devices.lock().unwrap().devices.list().len(),
        tailscale = ?crate::platform::tailscale_ipv4(),
        "host ready (TLS 1.3 control + sealed media)"
    );
    while !crate::platform::stop_requested() {
        match listener.accept() {
            Ok((tcp, peer)) => {
                let host = Arc::clone(&host);
                std::thread::Builder::new().name(format!("control-{peer}")).spawn(move || {
                    if let Err(e) = host.serve_connection(tcp, peer) {
                        info!(%peer, "control connection ended: {e:#}");
                    }
                })?;
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => warn!("accept failed: {e}"),
        }
    }
    info!("shutting down");
    crate::tray::set_status("Shutting down");
    let stop = host.session.lock().unwrap().as_ref().map(|s| Arc::clone(&s.stop));
    if let Some(stop) = stop {
        stop.store(true, Ordering::Release);
        let t = Instant::now();
        while host.session.lock().unwrap().is_some() && t.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    // Control threads poll their push queue every 100 ms: give them time to
    // deliver the final Idle before the process exits.
    std::thread::sleep(Duration::from_millis(400));
    if let Some(t) = tray {
        let _ = t.join();
    }
    Ok(())
}

static TEST_DROP_DONE: AtomicBool = AtomicBool::new(false);

fn test_drop_after() -> Option<u64> {
    static V: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("GS_TEST_DROP_CONTROL_AFTER_SECS").ok().and_then(|v| v.parse().ok()))
}

fn error(id: Option<u64>, code: &str, message: impl Into<String>) -> Envelope {
    Envelope::new(id, M::Error(ErrorReply { code: code.into(), message: message.into() }))
}

fn now_us() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_micros() as u64).unwrap_or(0)
}

/// Per-connection state.
struct Conn {
    id: u64,
    peer: SocketAddr,
    /// Our address on this connection (for the MAC sent in HELLO_OK).
    local: Option<std::net::IpAddr>,
    fp: Fingerprint,
    hello: Option<Hello>,
    pairing: Option<(HostPairing, String)>,
}

impl Host {
    fn library(&self) -> Vec<Game> {
        let config = LibraryConfig::load(&self.library_config);
        let mut games = veylith_game_library::discover(self.steam_root.as_deref(), &config);
        games.insert(0, self.builtin(&config, test_pattern_game()));
        if self.settings.lock().unwrap().desktop_in_library && !config.hidden.iter().any(|h| h == DESKTOP_ID) {
            games.insert(0, self.builtin(&config, desktop_game()));
        }
        games
    }

    /// A built-in entry with the user's override (title, artwork) applied.
    fn builtin(&self, config: &LibraryConfig, mut g: veylith_game_library::Game) -> veylith_game_library::Game {
        config.apply_override(&mut g);
        g
    }

    fn end_pairing(&self, success: bool) {
        self.pins.lock().unwrap().finish(success);
        *self.pending_pin.lock().unwrap() = None;
        if self.pin_dialog {
            crate::pin_dialog::finished(success);
        }
    }

    fn push_state(&self, owner: &Fingerprint, s: &Session) {
        self.listeners.lock().unwrap().retain(|(_, fp, tx)| fp != owner || tx.send(s.clone()).is_ok());
    }

    fn serve_connection(self: &Arc<Self>, tcp: TcpStream, peer: SocketAddr) -> Result<()> {
        tcp.set_nonblocking(false)?;
        let local = tcp.local_addr().ok().map(|a| a.ip());
        tcp.set_read_timeout(Some(Duration::from_secs(10)))?;
        tcp.set_write_timeout(Some(Duration::from_secs(10)))?;
        let mut s = tls::accept(&self.tls, tcp).context("TLS handshake")?;
        let fp = tls::peer_fingerprint(&s.conn).context("client sent no certificate")?;
        let paired = self.devices.lock().unwrap().name(&fp);
        info!(%peer, client = %fp.short(), paired = ?paired, "control connection");
        s.sock.set_read_timeout(Some(Duration::from_millis(100)))?;

        let (tx, rx) = mpsc::channel();
        let mut c = Conn { id: self.next_conn.fetch_add(1, Ordering::Relaxed), peer, local, fp, hello: None, pairing: None };
        self.listeners.lock().unwrap().push((c.id, fp, tx));
        let r = self.connection_loop(&mut s, &mut c, &rx);
        self.listeners.lock().unwrap().retain(|(id, ..)| *id != c.id);
        if c.pairing.take().is_some() {
            // Abandoned pairing attempt counts as a failure.
            self.end_pairing(false);
        }
        r
    }

    fn connection_loop(
        self: &Arc<Self>,
        s: &mut tls::ServerStream,
        c: &mut Conn,
        rx: &mpsc::Receiver<Session>,
    ) -> Result<()> {
        let mut inbuf: Vec<u8> = Vec::new();
        let mut tmp = [0u8; 16 * 1024];
        let mut last_rx = Instant::now();
        let mut last_auth_check = Instant::now();
        let started = Instant::now();
        loop {
            // Test hook (off unless the env var is set): drop this control
            // connection once after N seconds, leaving the session running,
            // to exercise client reconnects.
            if let Some(n) = test_drop_after() {
                if c.hello.is_some() && started.elapsed() >= Duration::from_secs(n) && !TEST_DROP_DONE.swap(true, Ordering::AcqRel) {
                    warn!(peer = %c.peer, "TEST HOOK: dropping control connection (GS_TEST_DROP_CONTROL_AFTER_SECS)");
                    let _ = s.sock.shutdown(std::net::Shutdown::Both);
                    anyhow::bail!("dropped by test hook");
                }
            }
            // Unsolicited session state for this device.
            while let Ok(state) = rx.try_recv() {
                if self.devices.lock().unwrap().contains(&c.fp) {
                    write_message(s, &Envelope::new(None, M::Session(state)))?;
                }
            }
            // Host shutdown: once the session is gone (final Idle delivered
            // above), close TLS and TCP gracefully so the client reads it all.
            if crate::platform::stop_requested() && self.session.lock().unwrap().is_none() {
                s.conn.send_close_notify();
                let _ = s.flush();
                let _ = s.sock.shutdown(std::net::Shutdown::Write);
                return Ok(());
            }
            // Revocation closes the connection (and the session, see watchdog).
            if last_auth_check.elapsed() >= Duration::from_secs(2) && c.pairing.is_none() && c.hello.is_some() {
                last_auth_check = Instant::now();
                if !self.devices.lock().unwrap().contains(&c.fp) {
                    let _ = write_message(s, &error(None, "unauthorized", "device was unpaired"));
                    anyhow::bail!("device unpaired");
                }
            }
            match s.read(&mut tmp) {
                Ok(0) => return Ok(()),
                Ok(n) => {
                    inbuf.extend_from_slice(&tmp[..n]);
                    last_rx = Instant::now();
                }
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                    let idle = if c.pairing.is_some() { Duration::from_secs(130) } else { CONTROL_IDLE };
                    if last_rx.elapsed() > idle {
                        anyhow::bail!("idle for {:?}", idle);
                    }
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
            while inbuf.len() >= 4 {
                let len = u32::from_be_bytes(inbuf[..4].try_into().unwrap()) as usize;
                anyhow::ensure!(len <= MAX_FRAME_LEN, "oversize frame ({len} bytes)");
                if inbuf.len() < 4 + len {
                    break;
                }
                let payload: Vec<u8> = inbuf.drain(..4 + len).skip(4).collect();
                let env = match Envelope::decode(&payload, Sender::Client) {
                    Ok(e) => e,
                    Err(e) => {
                        write_message(s, &e.to_error_reply())?;
                        continue;
                    }
                };
                if let Some(reply) = self.handle(c, env)? {
                    write_message(s, &reply)?;
                }
            }
        }
    }

    /// Handles one request; `Ok(None)` = no reply. `Err` closes the connection.
    fn handle(self: &Arc<Self>, c: &mut Conn, env: Envelope) -> Result<Option<Envelope>> {
        let id = env.id;
        let paired = self.devices.lock().unwrap().contains(&c.fp);
        if !paired && !env.message.is_pairing() {
            return Ok(Some(error(id, "unauthorized", "device is not paired; pair with a PIN first")));
        }
        Ok(Some(match env.message {
            M::PairRequest(req) => {
                if c.pairing.is_some() {
                    return Ok(Some(error(id, "bad_request", "pairing already in progress")));
                }
                match self.pins.lock().unwrap().issue(Instant::now()) {
                    Ok(issued) => {
                        let name = veylith_session_security::devices::sanitize_name(&req.name);
                        show_pin(&issued.pin.to_string(), &name, &c.fp);
                        *self.pending_pin.lock().unwrap() = Some(PendingPin { pin: issued.pin.to_string(), device: name.clone() });
                        if self.pin_dialog {
                            let secs = issued.expires_at.saturating_duration_since(Instant::now()).as_secs() as u32;
                            crate::pin_dialog::show(&issued.pin.to_string(), &name, secs);
                        }
                        c.pairing = Some((
                            HostPairing::new(self.identity.fingerprint(), c.fp, issued.pin, issued.expires_at),
                            name,
                        ));
                        let secs = issued.expires_at.saturating_duration_since(Instant::now()).as_secs() as u32;
                        Envelope::new(id, M::PairAccepted(PairAccepted { expires_in_s: secs, rounds: ROUNDS }))
                    }
                    Err(e) => {
                        warn!(peer = %c.peer, "pairing refused: {e}");
                        Envelope::new(id, M::PairFailed(PairFailed { reason: e.to_string() }))
                    }
                }
            }
            m if m.is_pairing() => {
                let Some((hp, name)) = c.pairing.as_mut() else {
                    return Ok(Some(error(id, "unexpected_type", "no pairing in progress")));
                };
                match hp.handle(&m, Instant::now()) {
                    Ok(Step::Send(out)) => Envelope::new(None, out),
                    Ok(Step::Done) => {
                        let name = name.clone();
                        c.pairing = None;
                        self.devices.lock().unwrap().add(c.fp, &name)?;
                        self.end_pairing(true);
                        info!(device = %name, fingerprint = %c.fp.short(), "device paired");
                        eprintln!("\n  Paired with \"{name}\".\n");
                        Envelope::new(None, M::PairOk(PairOk { host_name: Some(self.host_name.clone()) }))
                    }
                    Err(e) => {
                        c.pairing = None;
                        self.end_pairing(false);
                        warn!(peer = %c.peer, "pairing failed: {e}");
                        eprintln!("\n  Pairing failed ({e}). The PIN is no longer valid.\n");
                        match e.to_message() {
                            Some(out) => Envelope::new(None, out),
                            None => return Ok(None),
                        }
                    }
                }
            }
            M::Hello(h) => {
                info!(client = %h.client_name, codecs = ?h.codecs, max = %format!("{}x{}@{}", h.max_width, h.max_height, h.max_fps), "HELLO");
                c.hello = Some(h);
                let reply = Envelope::new(
                    id,
                    M::HelloOk(HelloOk {
                        host_name: self.host_name.clone(),
                        protocol: veylith_session_security::PROTOCOL_VERSION,
                        mac: c.local.and_then(crate::platform::mac_for_ip),
                        tailscale: crate::platform::tailscale_ipv4().map(|ip| ip.to_string()),
                        features: vec![veylith_session_security::framing::FEATURE_CLIENT_STATS.into()],
                    }),
                );
                // A reconnecting client learns the current session at once.
                if let Some(a) = self.session.lock().unwrap().as_ref().filter(|a| a.owner == c.fp) {
                    let _ = self.listeners.lock().unwrap().iter().find(|(cid, ..)| *cid == c.id).map(|(_, _, tx)| tx.send(a.info.clone()));
                }
                reply
            }
            M::Ping(p) => Envelope::new(id, M::Pong(Pong { t: p.t, host_t: now_us() })),
            M::LibraryRequest => {
                let games = self
                    .library()
                    .into_iter()
                    .map(|g| GameInfo {
                        art_rev: g.art_rev(),
                        has_cover: g.artwork.cover.is_some(),
                        has_hero: g.artwork.hero.is_some(),
                        has_logo: g.artwork.logo.is_some(),
                        id: g.id,
                        title: g.title,
                        source: g.source,
                        last_played: g.last_played,
                    })
                    .collect();
                Envelope::new(id, M::Library(Library { games }))
            }
            M::ArtworkRequest(req) => self.artwork(id, &req),
            M::SpeedTestRequest => self.speed_test(id, c),
            M::Launch(l) => self.launch(id, c, l),
            M::Stop => {
                let mut guard = self.session.lock().unwrap();
                match guard.as_mut() {
                    Some(a) if a.owner == c.fp => {
                        info!(game = %a.game_id, "STOP requested");
                        drop(guard);
                        let state = self.request_stop(&c.fp);
                        Envelope::new(id, M::Session(Session::state(state)))
                    }
                    Some(_) => error(id, "busy", "the running session belongs to another device"),
                    None => Envelope::new(id, M::Session(Session::state(SessionState::Idle))),
                }
            }
            M::Power(p) => {
                if !self.settings.lock().unwrap().remote_power {
                    return Ok(Some(error(
                        id,
                        "power_disabled",
                        "Shutting down from other devices is turned off on this PC. Turn on \"Shut down from paired devices\" in the host dashboard's settings.",
                    )));
                }
                let Some(action) = crate::platform::PowerAction::parse(&p.action) else {
                    return Ok(Some(error(id, "bad_request", "action must be shutdown, restart or sleep")));
                };
                let device = self.devices.lock().unwrap().name(&c.fp).unwrap_or_else(|| c.fp.short());
                if self.session.lock().unwrap().as_ref().is_some_and(|a| a.owner != c.fp) {
                    return Ok(Some(error(id, "busy", "another device is playing on this PC")));
                }
                warn!(?action, %device, "POWER requested");
                // End our own session first (game closed, display removed), then act.
                let state = self.request_stop(&c.fp);
                let host = Arc::clone(self);
                std::thread::spawn(move || {
                    let t = Instant::now();
                    while host.session.lock().unwrap().is_some() && t.elapsed() < Duration::from_secs(10) {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    if let Err(e) = crate::platform::power(action, &device) {
                        warn!("POWER {action:?} failed: {e}");
                    }
                });
                Envelope::new(id, M::Session(Session::state(state)))
            }
            M::ClientStats(st) => {
                // Kept with the owner's session (dashboard), logged every 10 s; no reply.
                let mut guard = self.session.lock().unwrap();
                if let Some(a) = guard.as_mut().filter(|a| a.owner == c.fp) {
                    if a.client_stats_logged.is_none_or(|t| t.elapsed() >= Duration::from_secs(10)) {
                        let ms = |us: Option<u32>| us.map(|u| format!("{:.1}", u as f64 / 1000.0)).unwrap_or_else(|| "-".into());
                        info!(
                            device = %a.device_name,
                            received_fps = st.received_fps_x10 as f64 / 10.0,
                            shown_fps = st.shown_fps_x10 as f64 / 10.0,
                            mbps = st.received_kbps as f64 / 1000.0,
                            lost = st.lost_frames,
                            idr = st.idr_requests,
                            decode_ms = %format!("{}/{}", ms(st.decode_avg_us), ms(st.decode_max_us)),
                            client_delay_ms = %ms(st.client_delay_avg_us),
                            rtt_ms = %ms(st.rtt_us),
                            audio_buffer_ms = %ms(st.audio_buffer_us),
                            audio_underruns = st.audio_underruns.unwrap_or(0),
                            decoder = st.decoder.as_deref().unwrap_or("-"),
                            output = st.output.as_deref().unwrap_or("-"),
                            "client stats"
                        );
                        a.client_stats_logged = Some(Instant::now());
                    }
                    a.client_stats = Some((Instant::now(), st));
                }
                return Ok(None);
            }
            M::Adjust(adj) => {
                let max_kbps = self.settings.lock().unwrap().max_bitrate_kbps.max(1_000);
                let guard = self.session.lock().unwrap();
                match guard.as_ref() {
                    Some(a) if a.owner == c.fp => {
                        let change = stream::Adjust {
                            bitrate_mbps: adj.bitrate_kbps.map(|k| k.clamp(1_000, max_kbps) as f64 / 1000.0),
                            audio: adj.audio.as_deref().map(stream::AudioRoute::parse),
                            monitor: adj.monitor.filter(|m| a.info.monitors.is_some_and(|n| *m < n)),
                        };
                        info!(game = %a.game_id, ?change, "ADJUST requested");
                        // Merge with a change the streaming loop has not taken yet.
                        let mut slot = a.adjust.lock().unwrap();
                        let prev = slot.take().unwrap_or_default();
                        *slot = Some(stream::Adjust {
                            bitrate_mbps: change.bitrate_mbps.or(prev.bitrate_mbps),
                            audio: change.audio.or(prev.audio),
                            monitor: change.monitor.or(prev.monitor),
                        });
                        drop(slot);
                        let mut info = a.info.clone();
                        if let Some(m) = change.monitor {
                            info.monitor = Some(m);
                        }
                        drop(guard);
                        if let Some(m) = change.monitor {
                            // Every listening client of this owner learns the shown monitor.
                            let snapshot = {
                                let mut g = self.session.lock().unwrap();
                                g.as_mut().map(|a| {
                                    a.info.monitor = Some(m);
                                    a.info.clone()
                                })
                            };
                            if let Some(s) = snapshot {
                                self.push_state(&c.fp, &s);
                            }
                        }
                        Envelope::new(id, M::Session(info))
                    }
                    Some(_) => error(id, "busy", "the running session belongs to another device"),
                    None => Envelope::new(id, M::Session(Session::state(SessionState::Idle))),
                }
            }
            other => error(id, "unexpected_type", format!("{} is not a client request", other.type_name())),
        }))
    }

    fn artwork(&self, id: Option<u64>, req: &ArtworkRequest) -> Envelope {
        let Some(game) = self.library().into_iter().find(|g| g.id == req.game_id) else {
            return error(id, "not_found", "unknown game id");
        };
        let path = match req.kind {
            ArtworkKind::Cover => game.artwork.cover,
            ArtworkKind::Hero => game.artwork.hero,
            ArtworkKind::Logo => game.artwork.logo,
            ArtworkKind::Header => game.artwork.header,
        };
        let Some(path) = path else { return error(id, "not_found", "no artwork of that kind") };
        match std::fs::metadata(&path) {
            Ok(m) if m.len() > MAX_ARTWORK_BYTES => return error(id, "too_large", "artwork file too large"),
            Ok(_) => {}
            Err(_) => return error(id, "not_found", "artwork file missing"),
        }
        let Ok(bytes) = std::fs::read(&path) else { return error(id, "not_found", "artwork unreadable") };
        let mime = match path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref() {
            Some("png") => "image/png",
            Some("jpg" | "jpeg") => "image/jpeg",
            Some("webp") => "image/webp",
            _ => "application/octet-stream",
        };
        Envelope::new(
            id,
            M::Artwork(veylith_session_security::framing::Artwork {
                game_id: req.game_id.clone(),
                kind: req.kind,
                mime: mime.into(),
                data_b64: base64::engine::general_purpose::STANDARD.encode(bytes),
            }),
        )
    }

    /// Starts a speed test on the media port (only while no session runs; the port is the session's).
    fn speed_test(&self, id: Option<u64>, c: &Conn) -> Envelope {
        if self.session.lock().unwrap().is_some() {
            return error(id, "busy", "a game session is running; stop it before testing the connection");
        }
        let (key, session_id) = match (SessionKey::generate(), random_session_id()) {
            (Ok(k), Ok(s)) => (k, s),
            _ => return error(id, "internal", "random number generator failure"),
        };
        let socket = match UdpSocket::bind((self.media_ip, self.media_port)) {
            Ok(s) => s,
            Err(_) => return error(id, "busy", "a speed test or session is already using the media port"),
        };
        let link = MediaLink::sealed(socket, &key, session_id, Role::Host);
        let device = c.fp.short();
        info!(%device, "SPEEDTEST");
        let spawned = std::thread::Builder::new().name("speedtest".into()).spawn(move || {
            if let Err(e) = crate::speedtest::run(&link) {
                warn!(%device, "speed test failed: {e:#}");
            }
        });
        if let Err(e) = spawned {
            return error(id, "internal", format!("starting speed test: {e}"));
        }
        let pace_mbps = self.settings.lock().unwrap().pace_mbps;
        Envelope::new(
            id,
            M::SpeedTest(SpeedTest {
                session_id,
                key_b64: key.to_b64(),
                media_port: self.media_port,
                steps_mbps: crate::speedtest::STEPS_MBPS.to_vec(),
                step_ms: crate::speedtest::STEP_MS,
                pace_mbps: if pace_mbps > 0.0 { pace_mbps.round() as u32 } else { 0 },
            }),
        )
    }

    fn launch(self: &Arc<Self>, id: Option<u64>, c: &Conn, l: Launch) -> Envelope {
        let mut guard = self.session.lock().unwrap();
        if let Some(a) = guard.as_ref() {
            if a.owner == c.fp && a.game_id == l.game_id && a.info.state != SessionState::Stopping {
                // Reconnect to the running session (same key and session id).
                return Envelope::new(id, M::Session(a.info.clone()));
            }
            return error(id, "busy", "another session is running; STOP it first");
        }
        let Some(game) = self.library().into_iter().find(|g| g.id == l.game_id) else {
            return error(id, "not_found", "unknown game id");
        };
        let mut mode = DisplayMode {
            width: l.width.clamp(640, 3840) & !1,
            height: l.height.clamp(360, 2160) & !1,
            refresh_hz: l.fps.clamp(24, 240),
        };
        if game.id == DESKTOP_ID {
            // The desktop keeps the primary monitor's aspect ratio: it is scaled on the GPU to the largest
            // size that fits both the requested resolution and the device's maximum (never upscaled).
            let Some((_, primary)) = crate::testbed::primary_display() else {
                return error(id, "internal", "no primary display found");
            };
            let (max_w, max_h) = c.hello.as_ref().map(|h| (h.max_width, h.max_height)).unwrap_or((3840, 2160));
            let (w, h) = veylith_capture::scale::fit_within(
                (primary.width, primary.height),
                (mode.width.min(max_w), mode.height.min(max_h)),
            );
            mode.width = w;
            mode.height = h;
        }
        let settings = self.settings.lock().unwrap().clone();
        let bitrate_kbps = l.bitrate_kbps.clamp(1_000, settings.max_bitrate_kbps.max(1_000));
        let client_hevc = c.hello.as_ref().is_some_and(|h| h.codecs.iter().any(|x| x.eq_ignore_ascii_case("hevc")));
        let codec = match settings.codec_choice() {
            CodecChoice::Fixed(c) => c,
            CodecChoice::Auto if client_hevc => Codec::Hevc,
            CodecChoice::Auto => Codec::H264,
        };
        let (key, session_id) = match (SessionKey::generate(), random_session_id()) {
            (Ok(k), Ok(s)) => (k, s),
            _ => return error(id, "internal", "random number generator failure"),
        };
        let socket = match UdpSocket::bind((self.media_ip, self.media_port)) {
            Ok(s) => s,
            Err(e) => return error(id, "internal", format!("media port unavailable: {e}")),
        };
        let info = Session {
            state: SessionState::PreparingDisplay,
            session_id: Some(session_id),
            media_port: Some(self.media_port),
            key_b64: Some(key.to_b64()),
            codec: Some(match codec {
                Codec::H264 => "h264".into(),
                Codec::Hevc => "hevc".into(),
            }),
            width: Some(mode.width),
            height: Some(mode.height),
            fps: Some(mode.refresh_hz),
            error: None,
            monitors: None,
            monitor: None,
        };
        let mut info = info;
        if game.id == DESKTOP_ID {
            let monitors = crate::testbed::desktop_monitors();
            let primary = crate::testbed::primary_display().map(|(n, _)| n);
            info.monitors = Some(monitors.len().min(255) as u8);
            info.monitor = monitors.iter().position(|(n, _)| Some(n) == primary.as_ref()).map(|i| i as u8);
        }
        let app = match game.id.as_str() {
            TEST_PATTERN_ID => App::TestPattern { beep: true },
            DESKTOP_ID => App::Desktop,
            _ => App::Exe {
                path: game.launch.exe.to_string_lossy().into_owned(),
                args: game.launch.args.clone(),
                match_exe: game.launch.match_prefix.clone(),
                workdir: game.launch.workdir.clone(),
            },
        };
        let opts = stream::Options {
            mode,
            codec: CodecChoice::Fixed(codec),
            bitrate_mbps: bitrate_kbps as f64 / 1000.0,
            bind: SocketAddr::new(self.media_ip, self.media_port),
            seconds: None,
            app,
            client: None,
            audio: stream::AudioRoute::parse(&l.audio),
            game_input: settings.game_input,
            adaptive_bitrate: l.adaptive_bitrate,
            fec_percent: if c.hello.as_ref().is_some_and(|h| h.features.iter().any(|f| f == veylith_session_security::framing::FEATURE_FEC)) {
                settings.fec_percent.min(50)
            } else {
                0
            },
            audio_opus: settings.audio_codec == "opus" && c.hello.as_ref().is_some_and(|h| h.audio.iter().any(|a| a == "opus")),
            event_pacing: settings.frame_pacing == "event",
        };
        let stop = Arc::new(AtomicBool::new(false));
        let link = Arc::new(
            MediaLink::sealed(socket, &key, session_id, Role::Host)
                .with_pacing(settings.pace_mbps, veylith_session_security::media_link::DEFAULT_PACE_BURST),
        );
        info!(game = %game.title, %mode, ?codec, bitrate_kbps, session_id, device = %c.fp.short(), "LAUNCH");
        let live = Arc::new(Mutex::new(stream::LiveStats::default()));
        *guard = Some(ActiveSession {
            owner: c.fp,
            game_id: game.id.clone(),
            title: game.title.clone(),
            info: info.clone(),
            stop: Arc::clone(&stop),
            live: Arc::clone(&live),
            adjust: Arc::default(),
            device_name: self.devices.lock().unwrap().name(&c.fp).unwrap_or_default(),
            started: Instant::now(),
            stop_requested_at: None,
            client_stats: None,
            client_stats_logged: None,
        });
        drop(guard);

        let host = Arc::clone(self);
        let owner = c.fp;
        let spawned = std::thread::Builder::new().name("session".into()).spawn(move || host.run_session(owner, session_id, opts, link, stop, live));
        if let Err(e) = spawned {
            *self.session.lock().unwrap() = None;
            return error(id, "internal", format!("starting session: {e}"));
        }
        Envelope::new(id, M::Session(info))
    }

    /// Ends the session. A session still not gone [STUCK_STOP] after the first request (teardown hung,
    /// e.g. on another program's window) is cleared so the host is usable again; its thread may finish
    /// later and will not touch a newer session. Returns the state to report.
    fn request_stop(&self, owner: &Fingerprint) -> SessionState {
        let mut g = self.session.lock().unwrap();
        let Some(a) = g.as_mut() else { return SessionState::Idle };
        a.stop.store(true, Ordering::Release);
        a.info.state = SessionState::Stopping;
        match a.stop_requested_at {
            None => {
                a.stop_requested_at = Some(Instant::now());
                SessionState::Stopping
            }
            Some(t) if t.elapsed() >= STUCK_STOP => {
                warn!(game = %a.game_id, "session did not finish stopping in {:?}; clearing it", STUCK_STOP);
                *g = None;
                drop(g);
                crate::tray::set_status("Idle");
                self.push_state(owner, &Session::state(SessionState::Idle));
                SessionState::Idle
            }
            Some(_) => SessionState::Stopping,
        }
    }

    fn set_state(&self, owner: &Fingerprint, state: SessionState) {
        let snapshot = {
            let mut g = self.session.lock().unwrap();
            let Some(a) = g.as_mut() else { return };
            if a.info.state == SessionState::Stopping && state != SessionState::Stopping {
                return;
            }
            a.info.state = state;
            let what = match state {
                SessionState::LaunchingGame | SessionState::PreparingDisplay => "Starting",
                SessionState::Streaming => "Streaming",
                SessionState::Reconnecting => "Waiting for the TV:",
                SessionState::Stopping => "Stopping",
                _ => "",
            };
            crate::tray::set_status(format!("{what} {}", a.title));
            a.info.clone()
        };
        self.push_state(owner, &snapshot);
    }

    fn run_session(
        self: Arc<Self>,
        owner: Fingerprint,
        session_id: u32,
        opts: stream::Options,
        link: Arc<MediaLink>,
        stop: Arc<AtomicBool>,
        live: Arc<Mutex<stream::LiveStats>>,
    ) {
        // Watchdog: revocation ends the session.
        let watchdog = {
            let host = Arc::clone(&self);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    if !host.devices.lock().unwrap().contains(&owner) {
                        warn!("session owner was unpaired; ending session");
                        stop.store(true, Ordering::Release);
                    }
                    for _ in 0..20 {
                        if stop.load(Ordering::Acquire) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            })
        };
        self.push_state(&owner, &self.session.lock().unwrap().as_ref().map(|a| a.info.clone()).unwrap_or_else(|| Session::state(SessionState::PreparingDisplay)));
        let events_host = Arc::clone(&self);
        let adjust = self.session.lock().unwrap().as_ref().map(|a| Arc::clone(&a.adjust)).unwrap_or_default();
        let ctl = Control {
            live,
            adjust,
            stop: Arc::clone(&stop),
            idle_timeout: Some(SESSION_IDLE),
            end_on_app_exit: true,
            on_event: {
                let mut ready = false;
                Box::new(move |e| {
                    if let Event::Mode(m) = e {
                        // Clients learn the real stream size from the next SESSION push.
                        if let Some(a) = events_host.session.lock().unwrap().as_mut() {
                            a.info.width = Some(m.width);
                            a.info.height = Some(m.height);
                        }
                        return;
                    }
                    let state = match e {
                        Event::Launching => SessionState::LaunchingGame,
                        Event::Ready => {
                            ready = true;
                            SessionState::Streaming
                        }
                        // Before the game is up, client presence does not change the state.
                        _ if !ready => return,
                        Event::ClientConnected(_) => SessionState::Streaming,
                        Event::ClientLost => SessionState::Reconnecting,
                        Event::Mode(_) => return,
                    };
                    events_host.set_state(&owner, state);
                })
            },
        };
        let result = stream::run_session(&opts, link, ctl);
        stop.store(true, Ordering::Release);
        let _ = watchdog.join();
        let final_state = match &result {
            Ok(reason) => {
                info!(?reason, "session ended");
                Session::state(SessionState::Idle)
            }
            Err(e) => {
                warn!("session failed: {e:#}");
                let mut s = Session::state(SessionState::Error);
                s.error = Some(format!("{e:#}"));
                s
            }
        };
        {
            // Only clear our own session (a stuck one may have been force-cleared and replaced).
            let mut g = self.session.lock().unwrap();
            if g.as_ref().and_then(|a| a.info.session_id) == Some(session_id) {
                *g = None;
            }
        }
        crate::tray::set_status("Idle");
        self.push_state(&owner, &final_state);
        if final_state.state == SessionState::Error {
            // Error is transient; the host is idle again.
            self.push_state(&owner, &Session::state(SessionState::Idle));
        }
    }
}

fn desktop_game() -> Game {
    Game {
        id: DESKTOP_ID.into(),
        title: "Desktop".into(),
        source: "builtin".into(),
        install_dir: None,
        launch: veylith_game_library::LaunchSpec { exe: PathBuf::new(), args: vec![], workdir: None, match_prefix: None },
        artwork: Default::default(),
        last_played: None,
        size_on_disk: None,
    }
}

fn test_pattern_game() -> Game {
    Game {
        id: TEST_PATTERN_ID.into(),
        title: "Test Pattern".into(),
        source: "builtin".into(),
        install_dir: None,
        launch: veylith_game_library::LaunchSpec { exe: PathBuf::new(), args: vec![], workdir: None, match_prefix: None },
        artwork: Default::default(),
        last_played: None,
        size_on_disk: None,
    }
}

fn show_pin(pin: &str, device: &str, fp: &Fingerprint) {
    info!(%device, client = %fp.short(), "pairing requested; PIN shown on console");
    eprintln!(
        "\n  ==============================================\n  \
         Pairing request from \"{device}\"\n  \
         Enter this PIN on the TV:   {pin}\n  \
         (valid 120 s; client fingerprint {})\n  \
         ==============================================\n",
        fp.short()
    );
    // Machine-readable line for automated tests on this PC (stdout only;
    // the PIN never leaves the host over the network).
    println!("PAIRING_PIN {pin}");
    let _ = io::stdout().flush();
}

/// `veylith-host devices [list | remove <fingerprint-prefix>]`.
pub fn devices_command(args: &[String]) -> Result<()> {
    let mut args = args.to_vec();
    let mut dir = data_dir();
    if let Some(i) = args.iter().position(|a| a == "--data-dir") {
        dir = args.get(i + 1).context("--data-dir needs a path")?.into();
        args.drain(i..i + 2);
    }
    let path = dir.join("paired.json");
    let mut store = PairedDevices::load(&path)?;
    match args.first().map(String::as_str).unwrap_or("list") {
        "list" => {
            if store.list().is_empty() {
                println!("no paired devices ({})", path.display());
            }
            for d in store.list() {
                println!("{}  {:<24} paired_at={}", d.fingerprint.to_hex(), d.name, d.paired_at);
            }
        }
        "remove" => {
            let prefix = args.get(1).context("remove needs a fingerprint prefix (see `devices list`)")?.to_ascii_lowercase();
            anyhow::ensure!(prefix.len() >= 4, "give at least 4 hex digits of the fingerprint");
            let matches: Vec<Fingerprint> =
                store.list().iter().map(|d| d.fingerprint).filter(|f| f.to_hex().starts_with(&prefix)).collect();
            anyhow::ensure!(matches.len() == 1, "{} devices match {prefix}", matches.len());
            store.remove(&matches[0])?;
            println!("removed {}; a running `veylith-host serve` disconnects it within 2 s", matches[0].to_hex());
        }
        other => anyhow::bail!("unknown devices subcommand {other} (list | remove <fingerprint-prefix>)"),
    }
    Ok(())
}

// ------------------------------------------------------------- dashboard

/// Splits a command-line style argument string ("a b \"c d\"") into args.
fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut any = false;
    for ch in s.chars() {
        match ch {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any {
                    out.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            c => {
                cur.push(c);
                any = true;
            }
        }
    }
    if any {
        out.push(cur);
    }
    out
}

fn str_arg<'a>(args: &'a serde_json::Value, k: &str) -> Option<&'a str> {
    args.get(k).and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty())
}

/// Inverse of [`split_args`] for the edit form (quotes arguments with spaces).
fn join_args(args: &[String]) -> String {
    args.iter().map(|a| if a.contains(char::is_whitespace) || a.is_empty() { format!("\"{a}\"") } else { a.clone() }).collect::<Vec<_>>().join(" ")
}

/// Optional image file argument: must exist when given.
fn opt_image(args: &serde_json::Value, k: &str) -> Result<Option<PathBuf>> {
    match str_arg(args, k) {
        None => Ok(None),
        Some(p) => {
            let p = PathBuf::from(p);
            anyhow::ensure!(p.is_file(), "{} does not exist", p.display());
            Ok(Some(p))
        }
    }
}

/// A validated manual library entry from the dashboard's add/edit form.
fn manual_entry_from_args(args: &serde_json::Value, id: String) -> Result<veylith_game_library::ManualEntry> {
    let title = str_arg(args, "title").context("title is required")?;
    let exe = PathBuf::from(str_arg(args, "exe").context("executable is required")?);
    anyhow::ensure!(exe.is_file(), "{} does not exist", exe.display());
    anyhow::ensure!(exe.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe")), "the program must be an .exe file");
    Ok(veylith_game_library::ManualEntry {
        id,
        title: title.to_string(),
        args: str_arg(args, "args").map(split_args).unwrap_or_default(),
        workdir: match str_arg(args, "workdir") {
            None => None,
            Some(d) => {
                anyhow::ensure!(std::path::Path::new(d).is_dir(), "start-in folder {d} does not exist");
                Some(PathBuf::from(d))
            }
        },
        match_prefix: match str_arg(args, "match_prefix") {
            None => None,
            Some(p) => {
                anyhow::ensure!(
                    crate::platform::is_safe_match_prefix(p),
                    "game folder {p} is too broad (a drive, Windows or Program Files itself); choose the game's own folder"
                );
                anyhow::ensure!(std::path::Path::new(p).is_dir(), "game folder {p} does not exist");
                Some(p.trim_end_matches('\\').to_string())
            }
        },
        cover: opt_image(args, "cover")?,
        hero: opt_image(args, "hero")?,
        logo: opt_image(args, "logo")?,
        exe,
    })
}

impl crate::dashboard::Backend for Host {
    fn command(&self, cmd: &str, args: &serde_json::Value) -> Result<serde_json::Value> {
        use serde_json::json;
        Ok(match cmd {
            "overview" => {
                let session = self.session.lock().unwrap().as_ref().map(|a| {
                    json!({
                        "game_id": a.game_id,
                        "title": a.title,
                        "state": format!("{:?}", a.info.state),
                        "device": a.device_name,
                        "elapsed_s": a.started.elapsed().as_secs(),
                        "live": a.live.lock().unwrap().clone(),
                        // The client's own numbers (CLIENT_STATS); null if it sends none or they are stale.
                        "client": a.client_stats.as_ref().filter(|(t, _)| t.elapsed() < Duration::from_secs(6)).map(|(_, st)| st),
                    })
                });
                json!({
                    "host_name": self.host_name,
                    "fingerprint": self.identity.fingerprint().short(),
                    "port": self.media_port,
                    "settings": self.settings.lock().unwrap().clone(),
                    "pending_pin": self.pending_pin.lock().unwrap().clone(),
                    "pairing_locked": self.pins.lock().unwrap().is_locked(),
                    "paired_devices": self.devices.lock().unwrap().devices.list().len(),
                    "session": session,
                })
            }
            "library" => {
                let config = LibraryConfig::load(&self.library_config);
                let mut games = veylith_game_library::discover_all(self.steam_root.as_deref(), &config);
                games.insert(0, self.builtin(&config, test_pattern_game()));
                if self.settings.lock().unwrap().desktop_in_library {
                    games.insert(0, self.builtin(&config, desktop_game()));
                }
                let list: Vec<_> = games
                    .iter()
                    .map(|g| {
                        let manual = g.id.strip_prefix("manual:").and_then(|mid| config.manual.iter().find(|m| m.id == mid));
                        json!({
                            "id": g.id,
                            "title": g.title,
                            "source": g.source,
                            "hidden": config.hidden.contains(&g.id),
                            "has_cover": g.artwork.cover.is_some(),
                            "has_hero": g.artwork.hero.is_some(),
                            "last_played": g.last_played,
                            "exe": g.launch.exe,
                            "match_prefix": g.launch.match_prefix,
                            "manual": manual.is_some(),
                            "art_rev": g.art_rev(),
                            // Current values for the edit form.
                            "edit": match manual {
                                Some(m) => json!({
                                    "title": m.title, "exe": m.exe, "args": join_args(&m.args), "workdir": m.workdir,
                                    "match_prefix": m.match_prefix, "cover": m.cover, "hero": m.hero, "logo": m.logo,
                                }),
                                None => {
                                    let o = config.overrides.get(&g.id).cloned().unwrap_or_default();
                                    json!({ "title": o.title, "cover": o.cover, "hero": o.hero, "logo": o.logo })
                                }
                            },
                        })
                    })
                    .collect();
                json!({ "games": list })
            }
            "add_game" => {
                let mut config = LibraryConfig::load(&self.library_config);
                let title = str_arg(args, "title").context("title is required")?;
                let id = config.new_manual_id(title);
                let entry = manual_entry_from_args(args, id.clone())?;
                config.manual.push(entry);
                config.save(&self.library_config)?;
                info!(%id, %title, "game added from the dashboard");
                json!({ "id": format!("manual:{id}") })
            }
            "edit_game" => {
                let id = str_arg(args, "id").context("id")?.to_string();
                let mut config = LibraryConfig::load(&self.library_config);
                if let Some(mid) = id.strip_prefix("manual:") {
                    let i = config.manual.iter().position(|m| m.id == mid).context("no such game")?;
                    config.manual[i] = manual_entry_from_args(args, mid.to_string())?;
                } else {
                    let known = id == TEST_PATTERN_ID
                        || id == DESKTOP_ID
                        || veylith_game_library::discover_all(self.steam_root.as_deref(), &config).iter().any(|g| g.id == id);
                    anyhow::ensure!(known, "no such game");
                    let o = veylith_game_library::GameOverride {
                        title: str_arg(args, "title").map(str::to_string),
                        cover: opt_image(args, "cover")?,
                        hero: opt_image(args, "hero")?,
                        logo: opt_image(args, "logo")?,
                    };
                    if o.is_empty() {
                        config.overrides.remove(&id);
                    } else {
                        config.overrides.insert(id.clone(), o);
                    }
                }
                config.save(&self.library_config)?;
                info!(%id, "game edited from the dashboard");
                json!({})
            }
            "remove_game" => {
                let id = str_arg(args, "id").context("id")?;
                let mid = id.strip_prefix("manual:").context("only games added by hand can be removed; hide others")?;
                let mut config = LibraryConfig::load(&self.library_config);
                let before = config.manual.len();
                config.manual.retain(|m| m.id != mid);
                anyhow::ensure!(config.manual.len() < before, "no such game");
                config.save(&self.library_config)?;
                json!({})
            }
            "set_hidden" => {
                let id = str_arg(args, "id").context("id")?.to_string();
                anyhow::ensure!(id != TEST_PATTERN_ID, "the test pattern cannot be hidden");
                let hidden = args.get("hidden").and_then(|v| v.as_bool()).unwrap_or(true);
                let mut config = LibraryConfig::load(&self.library_config);
                config.hidden.retain(|h| h != &id);
                if hidden {
                    config.hidden.push(id);
                }
                config.save(&self.library_config)?;
                json!({})
            }
            "devices" => {
                let d = self.devices.lock().unwrap().devices.list().to_vec();
                let active = self.session.lock().unwrap().as_ref().map(|a| a.owner);
                let list: Vec<_> = d
                    .iter()
                    .map(|x| json!({
                        "fingerprint": x.fingerprint.to_hex(),
                        "short": x.fingerprint.short(),
                        "name": x.name,
                        "paired_at": x.paired_at,
                        "in_session": active == Some(x.fingerprint),
                    }))
                    .collect();
                json!({ "devices": list })
            }
            "remove_device" => {
                let fp = Fingerprint::from_hex(str_arg(args, "fingerprint").context("fingerprint")?).context("bad fingerprint")?;
                let removed = self.devices.lock().unwrap().remove(&fp)?;
                anyhow::ensure!(removed, "device not found");
                info!(device = %fp.short(), "device removed from the dashboard");
                json!({})
            }
            "stop_session" => {
                let owner = self.session.lock().unwrap().as_ref().map(|a| a.owner).context("no game is running")?;
                info!("stop requested from the dashboard");
                self.request_stop(&owner);
                json!({})
            }
            "autostart_get" => json!({ "enabled": crate::autostart::get()?.is_some() }),
            "autostart_set" => {
                if args.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false) {
                    crate::autostart::enable()?;
                } else {
                    crate::autostart::disable()?;
                }
                json!({ "enabled": crate::autostart::get()?.is_some() })
            }
            "unlock_pairing" => {
                self.pins.lock().unwrap().unlock();
                json!({})
            }
            "save_settings" => {
                let mut s = self.settings.lock().unwrap().clone();
                if let Some(c) = str_arg(args, "codec") {
                    anyhow::ensure!(["auto", "h264", "hevc"].contains(&c), "codec must be auto, h264 or hevc");
                    s.codec = c.into();
                }
                if let Some(p) = args.get("pace_mbps").and_then(|v| v.as_f64()) {
                    anyhow::ensure!((0.0..=1000.0).contains(&p), "pacing must be 0-1000 Mbit/s");
                    s.pace_mbps = p;
                }
                if let Some(d) = args.get("desktop_in_library").and_then(|v| v.as_bool()) {
                    s.desktop_in_library = d;
                }
                if let Some(d) = args.get("game_input").and_then(|v| v.as_bool()) {
                    s.game_input = d;
                }
                if let Some(d) = args.get("remote_power").and_then(|v| v.as_bool()) {
                    s.remote_power = d;
                }
                if let Some(f) = args.get("fec_percent").and_then(|v| v.as_u64()) {
                    anyhow::ensure!(f <= 50, "error correction must be 0-50 %");
                    s.fec_percent = f as u32;
                }
                if let Some(a) = str_arg(args, "audio_codec") {
                    anyhow::ensure!(["opus", "pcm"].contains(&a), "audio must be opus or pcm");
                    s.audio_codec = a.into();
                }
                if let Some(p) = str_arg(args, "frame_pacing") {
                    anyhow::ensure!(["grid", "event"].contains(&p), "frame pacing must be grid or event");
                    s.frame_pacing = p.into();
                }
                if let Some(b) = args.get("max_bitrate_kbps").and_then(|v| v.as_u64()) {
                    anyhow::ensure!((1_000..=150_000).contains(&b), "bitrate cap must be 1-150 Mbit/s");
                    s.max_bitrate_kbps = b as u32;
                }
                s.save(&self.settings_path)?;
                *self.settings.lock().unwrap() = s.clone();
                info!(settings = ?s, "settings saved (apply to the next session)");
                json!({ "settings": s })
            }
            other => anyhow::bail!("unknown command {other}"),
        })
    }

    fn artwork(&self, game_id: &str, kind: &str) -> Option<(String, Vec<u8>)> {
        let config = LibraryConfig::load(&self.library_config);
        let g = veylith_game_library::discover_all(self.steam_root.as_deref(), &config).into_iter().find(|g| g.id == game_id)?;
        let path = match kind {
            "cover" => g.artwork.cover,
            "hero" => g.artwork.hero,
            "logo" => g.artwork.logo,
            "header" => g.artwork.header,
            _ => None,
        }?;
        let mime = match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "webp" => "image/webp",
            _ => return None,
        };
        Some((mime.into(), std::fs::read(path).ok()?))
    }
}

#[cfg(test)]
mod tests {
    use super::split_args;

    #[test]
    fn args_split_with_quotes() {
        assert_eq!(split_args(r#"-applaunch 123 "C:\a b\c" -x"#), vec!["-applaunch", "123", r"C:\a b\c", "-x"]);
        assert_eq!(split_args("  "), Vec::<String>::new());
        assert_eq!(split_args(r#""""#), vec![""]);
    }
}
