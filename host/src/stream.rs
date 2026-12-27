//! Media sender: virtual display + game, capture, encode, audio, input.
//!
//! * `veylith-host stream --insecure-dev-stream`: Dev stream v0 over plain UDP
//!   (**insecure by design**, SECURITY.md exception; [`run`]).
//! * `veylith-host serve`: the same pipeline over a sealed [`MediaLink`]
//!   (PROTOCOL.md v1 §4), driven by the session manager ([`run_session`]).

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use veylith_display::DisplayMode;
use veylith_encoder::{Codec, EncoderConfig};
use veylith_protocol::{self as proto, Message};
use tracing::{info, warn};

use crate::encode_test::pct;
use veylith_session_security::media_link::{MediaLink, RecvStats};
use crate::pacer::{Decision, FramePacer};
use crate::platform;
use crate::testbed::{App, Testbed};

const CLIENT_TIMEOUT: Duration = Duration::from_secs(3);
/// Longest wait for the game's first window before streaming anyway.
const GAME_WINDOW_WAIT: Duration = Duration::from_secs(300);
/// IDR requests within this time after a forced IDR are ignored (the IDR is
/// still in flight; ~RTT + its own send time at the paced rate).
const IDR_REQUEST_DEBOUNCE_MS: u64 = 250;
/// HELLO `codecs` bitmask bits (PROTOCOL.md).
const CODECS_H264: u8 = 0x01;
const CODECS_HEVC: u8 = 0x02;

/// `--codec`: a fixed codec, or `Auto` = HEVC when the client's HELLO
/// advertises it (codecs bit1), else H.264 (PROTOCOL.md, codec negotiation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecChoice {
    Auto,
    Fixed(Codec),
}

impl CodecChoice {
    /// The codec to stream to a client with HELLO `codecs` bitmask.
    pub fn resolve(self, client_codecs: u8) -> Codec {
        match self {
            CodecChoice::Fixed(c) => c,
            CodecChoice::Auto if client_codecs & CODECS_HEVC != 0 => Codec::Hevc,
            CodecChoice::Auto => Codec::H264,
        }
    }
}

fn wire_codec(c: Codec) -> u8 {
    match c {
        Codec::H264 => proto::CODEC_H264,
        Codec::Hevc => proto::CODEC_HEVC,
    }
}

pub struct Options {
    pub mode: DisplayMode,
    pub codec: CodecChoice,
    pub bitrate_mbps: f64,
    pub bind: SocketAddr,
    pub seconds: Option<f64>,
    pub app: App,
    /// Client to probe before it connects (host-initiated flow, so a
    /// host firewall treats the client's traffic as replies).
    pub client: Option<SocketAddr>,
    /// Where the sound plays (LAUNCH `audio`).
    pub audio: AudioRoute,
    /// Keyboard/mouse from the client in game sessions (always on in Desktop sessions).
    pub game_input: bool,
    /// Automatic bitrate: `bitrate_mbps` is the ceiling, lowered while the client loses frames
    /// (ratecontrol.rs).
    pub adaptive_bitrate: bool,
    /// VIDEO_FEC parity per frame, % of its fragments (0 = off; only for clients that handle it).
    pub fec_percent: u32,
    /// Send audio as Opus (the client listed "opus" and the host setting allows it).
    pub audio_opus: bool,
    /// Event-driven frame pacing instead of the fixed encode grid (pacer.rs).
    pub event_pacing: bool,
}

/// Where a session's sound plays (PROTOCOL.md LAUNCH `audio`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AudioRoute {
    /// Streamed and still audible on the PC (behaviour before the option existed).
    #[default]
    Both,
    /// Streamed; muted on the PC (per-app mute, restored when the session ends).
    Tv,
    /// Not streamed; only on the PC.
    Pc,
}

impl AudioRoute {
    pub fn parse(s: &str) -> Self {
        match s {
            "tv" => Self::Tv,
            "pc" => Self::Pc,
            _ => Self::Both,
        }
    }
}

/// Session-manager hooks for [`run_session`].
pub struct Control {
    /// Set to end the session (STOP, shutdown).
    pub stop: Arc<AtomicBool>,
    /// End when no client has been heard from for this long.
    pub idle_timeout: Option<Duration>,
    /// End when the game exits (after it was seen running).
    pub end_on_app_exit: bool,
    /// Progress notifications (called on the streaming thread).
    pub on_event: Box<dyn FnMut(Event) + Send>,
    /// Latest 5 s stream statistics (for the dashboard).
    pub live: Arc<Mutex<LiveStats>>,
    /// Pending in-session change (ADJUST), taken by the streaming loop.
    pub adjust: Arc<Mutex<Option<Adjust>>>,
}

/// A change to the running stream (PROTOCOL.md ADJUST); `None` keeps the current value.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Adjust {
    pub bitrate_mbps: Option<f64>,
    pub audio: Option<AudioRoute>,
    /// Desktop sessions: index into [`crate::testbed::desktop_monitors`].
    pub monitor: Option<u8>,
}

/// Rolling statistics of the running stream (updated every 5 s).
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct LiveStats {
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub mbps: f64,
    pub encode_p50_ms: f64,
    pub encode_p99_ms: f64,
    pub keyframes: u64,
    pub idr_requests: u64,
    pub client: Option<String>,
    pub controllers: u64,
}

impl Default for Control {
    fn default() -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(false)),
            idle_timeout: None,
            end_on_app_exit: false,
            on_event: Box::new(|_| {}),
            live: Arc::new(Mutex::new(LiveStats::default())),
            adjust: Arc::new(Mutex::new(None)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// The stream size (the display's actual mode), before any other event.
    Mode(veylith_display::DisplayMode),
    /// Display and encoder are up; the game has not shown a window yet.
    Launching,
    /// The game's window is on the virtual display (or the launch wait ran out).
    Ready,
    ClientConnected(SocketAddr),
    ClientLost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    Requested,
    Duration,
    Interrupted,
    IdleTimeout,
    AppExited,
}

#[derive(Default)]
struct Shared {
    client: Mutex<Option<(SocketAddr, Instant)>>,
    force_idr: AtomicBool,
    /// HELLO codecs bitmask of the current client.
    client_codecs: AtomicU8,
    idr_requests: AtomicU64,
    idr_requests_ignored: AtomicU64,
    pads_active: AtomicU64,
    /// When the last requested IDR was encoded (ms since `epoch`).
    last_forced_idr_ms: AtomicU64,
    epoch: std::sync::OnceLock<Instant>,
    stop: AtomicBool,
    /// Game sessions: the virtual display's rectangle; the injected mouse is kept inside it.
    mouse_clip: Mutex<Option<veylith_display::Rect>>,
    /// A client sent mouse input (game sessions start drawing the game's cursor into the stream).
    mouse_seen: AtomicBool,
}

fn host_time_us(freq: i64) -> u64 {
    (veylith_capture::qpc_now() as i128 * 1_000_000 / freq as i128) as u64
}

/// Dev stream v0: plain UDP on `opts.bind` (insecure, see module docs).
pub fn run(opts: &Options) -> Result<()> {
    warn!(
        bind = %opts.bind,
        "INSECURE dev stream: unencrypted, unauthenticated UDP. Use only on a trusted LAN (SECURITY.md)."
    );
    let socket = UdpSocket::bind(opts.bind).with_context(|| format!("binding {}", opts.bind))?;
    let link = MediaLink::plain(socket)
        .with_pacing(veylith_session_security::media_link::DEFAULT_PACE_MBPS, veylith_session_security::media_link::DEFAULT_PACE_BURST);
    let reason = run_session(opts, Arc::new(link), Control::default())?;
    info!(?reason, "stream ended");
    Ok(())
}

/// Runs one streaming session over `link` until `ctl` or `opts` ends it.
pub fn run_session(opts: &Options, link: Arc<MediaLink>, mut ctl: Control) -> Result<EndReason> {
    // Short timeout: the control loop also runs the input timeout check and forwards rumble.
    link.socket().set_read_timeout(Some(Duration::from_millis(10)))?;
    let shared = Arc::new(Shared::default());
    let freq = veylith_capture::qpc_frequency();

    // Keyboard/mouse: always in Desktop sessions, in games if the host allows it (SECURITY.md).
    let desktop_session = matches!(opts.app, crate::testbed::App::Desktop);
    let kbm = desktop_session || opts.game_input;

    // Control receiver: HELLO / IDR_REQUEST / PING.
    let control = {
        let link = Arc::clone(&link);
        let ext_stop = Arc::clone(&ctl.stop);
        let shared = Arc::clone(&shared);
        std::thread::Builder::new().name("dev-stream-control".into()).spawn(move || {
            let mut buf = [0u8; 2048];
            let mut out = Vec::new();
            // Virtual controllers live on this thread (input is applied the
            // moment it arrives, never behind video work).
            let mut pads = match veylith_input::vigem::ViGEmBackend::new() {
                Ok(b) => Some(veylith_input::PadManager::new(Box::new(b))),
                Err(e) => {
                    warn!("controller input disabled: {e}");
                    None
                }
            };
            let mut last_input_log = Instant::now();
            let mut desk = kbm.then(crate::desktop_input::DesktopInput::default);
            let mut rstats = RecvStats::default();
            // Rumble per pad: (large, small, seq, last sent, changed since last send).
            let mut rumble = [(0u8, 0u8, 0u32, Instant::now(), false); 4];
            while !shared.stop.load(Ordering::Acquire) && !ext_stop.load(Ordering::Acquire) {
                if let Some(p) = pads.as_mut() {
                    p.tick(Instant::now());
                    // Game rumble → the current client: at once on change, every 100 ms while a motor
                    // runs (clients stop motors after 300 ms without RUMBLE), "off" sent twice.
                    let client = shared.client.lock().unwrap().map(|(a, _)| a);
                    let changed = p.take_rumble();
                    for (pad, large, small) in changed.iter().copied() {
                        if let Some(r) = rumble.get_mut(pad as usize) {
                            if (r.0, r.1) != (large, small) {
                                (r.0, r.1, r.4) = (large, small, true);
                            }
                        }
                    }
                    if let Some(dest) = client {
                        for (pad, r) in rumble.iter_mut().enumerate() {
                            let fresh = r.4;
                            let resend = (r.0, r.1) != (0, 0) && r.3.elapsed() >= Duration::from_millis(100);
                            if fresh || resend {
                                let times = if fresh && (r.0, r.1) == (0, 0) { 2 } else { 1 };
                                for _ in 0..times {
                                    r.2 = r.2.wrapping_add(1);
                                    proto::encode(&Message::Rumble { pad: pad as u8, large: r.0, small: r.1, seq: r.2 }, &mut out);
                                    let _ = link.send_to(&out, dest);
                                }
                                r.3 = Instant::now();
                                r.4 = false;
                            }
                        }
                    }
                    shared.pads_active.store(p.active_pads() as u64, Ordering::Relaxed);
                    if last_input_log.elapsed() >= Duration::from_secs(5) && p.stats.packets > 0 {
                        info!(pads = p.active_pads(), stats = ?p.stats, "input stats");
                        last_input_log = Instant::now();
                    }
                }
                if let Some(d) = desk.as_mut() {
                    d.tick(Instant::now());
                }
                let Ok(Some((datagram, from))) = link.recv(&mut buf, &mut rstats) else { continue };
                match proto::decode(datagram) {
                    Ok(Message::Hello { max_width, max_height, max_fps, codecs }) => {
                        let mut c = shared.client.lock().unwrap();
                        let new = c.is_none_or(|(a, t)| a != from || t.elapsed() > CLIENT_TIMEOUT);
                        if new {
                            info!(%from, max_width, max_height, max_fps, codecs, "client connected");
                            shared.force_idr.store(true, Ordering::Release);
                        }
                        shared.client_codecs.store(codecs, Ordering::Release);
                        *c = Some((from, Instant::now()));
                    }
                    Ok(Message::IdrRequest { last_good_frame_id }) => {
                        shared.idr_requests.fetch_add(1, Ordering::Relaxed);
                        // Clients repeat the request every 100 ms until a
                        // keyframe arrives; requests sent before our last IDR
                        // could have reached them must not trigger another
                        // (each IDR is a large burst).
                        let now_ms = shared.epoch.get_or_init(Instant::now).elapsed().as_millis() as u64;
                        let last = shared.last_forced_idr_ms.load(Ordering::Acquire);
                        if last != 0 && now_ms.saturating_sub(last) < IDR_REQUEST_DEBOUNCE_MS {
                            shared.idr_requests_ignored.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                        shared.force_idr.store(true, Ordering::Release);
                        tracing::debug!(last_good_frame_id, "IDR requested");
                    }
                    Ok(Message::InputGamepad(g)) => {
                        // Only the current client may drive the pads.
                        let current = shared.client.lock().unwrap().map(|(a, _)| a);
                        if current != Some(from) {
                            tracing::debug!(%from, "input from non-current client ignored");
                        } else if let Some(p) = pads.as_mut() {
                            if let Err(e) = p.apply(&g, Instant::now()) {
                                warn!("applying controller input failed: {e}");
                            }
                        }
                    }
                    Ok(m @ (Message::InputMouse(_) | Message::InputKey(_) | Message::InputText { .. })) => {
                        let current = shared.client.lock().unwrap().map(|(a, _)| a);
                        match desk.as_mut() {
                            Some(d) if current == Some(from) => match &m {
                                Message::InputMouse(mi) => {
                                    shared.mouse_seen.store(true, Ordering::Relaxed);
                                    d.clip = *shared.mouse_clip.lock().unwrap();
                                    d.mouse(mi, Instant::now())
                                }
                                Message::InputKey(ki) => d.keys(ki, Instant::now()),
                                Message::InputText { seq, text } => d.text(*seq, text, Instant::now()),
                                _ => {}
                            },
                            Some(_) => tracing::debug!(%from, "input from non-current client ignored"),
                            None => tracing::debug!("keyboard/mouse input ignored (not allowed in game sessions)"),
                        }
                    }
                    Ok(Message::Ping { client_time_us }) => {
                        proto::encode(&Message::Pong { client_time_us, host_time_us: host_time_us(freq) }, &mut out);
                        let _ = link.send_to(&out, from);
                    }
                    Ok(other) => tracing::debug!(?other, "ignoring unexpected message"),
                    Err(e) => tracing::debug!(%from, "bad datagram: {e}"),
                }
            }
            if rstats.rejected > 0 {
                warn!(rejected = rstats.rejected, "media datagrams failed authentication and were dropped");
            }
        })?
    };

    let result = stream_loop(opts, &link, &shared, freq, &mut ctl);
    shared.stop.store(true, Ordering::Release);
    let _ = control.join();
    result
}

fn stream_loop(
    opts: &Options,
    link: &Arc<MediaLink>,
    shared: &Arc<Shared>,
    freq: i64,
    ctl: &mut Control,
) -> Result<EndReason> {
    let mut tb = Testbed::start(opts.mode, &opts.app)?;
    // The display may run at a different (offered) mode than requested: stream what it really is.
    let mode = tb.mode();
    if mode != opts.mode {
        info!(requested = %opts.mode, actual = %mode, "streaming at the display's actual mode");
    }
    (ctl.on_event)(Event::Mode(mode));
    let game_session = !matches!(opts.app, crate::testbed::App::Desktop);
    let mut crop_logged = None;
    let game_kbm = opts.game_input && !matches!(opts.app, crate::testbed::App::Desktop);
    if game_kbm {
        *shared.mouse_clip.lock().unwrap() = tb.display_rect();
        // Games with a hardware cursor: duplicated frames do not contain it, so draw it into the
        // stream like in Desktop sessions (skipped while the game hides its cursor).
        tb.capture.set_track_pointer(true);
    }

    // Game audio: WASAPI process loopback of the game's process tree, 5 ms
    // PCM packets sent straight from the capture thread to the client. For
    // launcher-started games the PID changes once the game process exists,
    // so it is re-resolved every second (see `tb.audio_pid()`).
    let audio_seq = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let mut route = opts.audio;
    let target_for = |tb: &Testbed, route: AudioRoute| if route == AudioRoute::Pc { None } else { tb.audio_target() };
    let mut audio_target = target_for(&tb, route);
    let mut audio = audio_target.and_then(|t| start_audio(t, link, shared, &audio_seq, opts.audio_opus));
    // AudioRoute::Tv: mute the PC's output device (after the loopback tap, so the stream keeps the sound; a per-app
    // mute silenced the capture too) and set the streamed sessions' mixer volume to 100 % (the app's slider applies
    // before the tap: 50 % streamed 6 dB quieter). Both restored at session end.
    let tv_mute = || {
        (
            veylith_audio::session_mute::SessionMute::with(false, Some(1.0)),
            veylith_audio::session_mute::EndpointMute::new(crate::platform::audio_mute_marker()),
        )
    };
    let mut host_mute = (route == AudioRoute::Tv).then(tv_mute);
    info!(?route, "audio route");
    let mut last_audio_check = Instant::now();
    let fps = mode.refresh_hz;
    let mut bitrate_bps = (opts.bitrate_mbps * 1e6) as u64;
    let make_encoder = |device: &windows::Win32::Graphics::Direct3D11::ID3D11Device, codec: Codec, bitrate_bps: u64| {
        // AMF on AMD, the Media Foundation hardware encoder elsewhere (NVIDIA, Intel); VEYLITH_ENCODER=amf|mf forces one.
        veylith_encoder::open(
            device,
            EncoderConfig {
                codec,
                width: mode.width,
                height: mode.height,
                fps,
                bitrate_bps,
                idr_interval_frames: fps * 10,
            },
            veylith_encoder::Backend::from_env(),
        )
        .inspect(|e| info!(encoder = e.name(), "video encoder"))
    };
    let mut rate = crate::ratecontrol::RateController::new(bitrate_bps, Instant::now());
    let mut adaptive = opts.adaptive_bitrate;
    info!(adaptive, "automatic bitrate");
    // One-second window for HOST_STATS and automatic bitrate.
    let mut sec_start = Instant::now();
    let (mut sec_captured, mut sec_frames, mut sec_bytes, mut sec_encode_us, mut sec_encode_max) = (0u32, 0u32, 0u64, 0u64, 0u64);
    // Before a client connects, Auto starts with H.264; the encoder is
    // rebuilt when the connected client's capabilities call for another codec.
    let mut codec = opts.codec.resolve(0);
    let mut encoder = make_encoder(tb.capture.device(), codec, bitrate_bps)?;
    // Encoder failures in the last 10 s; a single stall (an encode that gives no output within the
    // encoder's 500 ms limit while a game saturates the GPU) rebuilds the encoder instead of ending
    // the session, which would also close the game.
    let mut encode_failures: Vec<Instant> = Vec::new();
    // Test hook: VEYLITH_TEST_ENCODE_FAIL=N makes encodes number N, N+1, ... (N+k-1 for
    // VEYLITH_TEST_ENCODE_FAIL_COUNT=k, default 1) fail, to exercise the recovery above.
    let fail_at: Option<u64> = std::env::var("VEYLITH_TEST_ENCODE_FAIL").ok().and_then(|v| v.parse().ok());
    let fail_count: u64 = std::env::var("VEYLITH_TEST_ENCODE_FAIL_COUNT").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
    let mut encode_no: u64 = 0;
    info!(display = tb.gdi_name(), sealed = link.is_sealed(), "streaming; waiting for a client HELLO");
    // Until the game's window exists the virtual display shows only the
    // desktop backdrop (and possibly the taskbar): report Launching so the TV
    // keeps its "Launching game" screen up. Fallback after GAME_WINDOW_WAIT.
    let mut ready = tb.game_window_seen();
    let launch_started = Instant::now();
    (ctl.on_event)(if ready { Event::Ready } else { Event::Launching });
    // With FEC the parity datagram carries 4 more header bytes than a data fragment: keep both within one datagram.
    let fec_percent = opts.fec_percent;
    let max_payload = link.max_fragment_payload() - if fec_percent > 0 { 4 } else { 0 };
    // Test hook: VEYLITH_TEST_DROP_PERCENT=p drops that share of outgoing video datagrams (data and parity) at random.
    let drop_pct: u32 = std::env::var("VEYLITH_TEST_DROP_PERCENT").ok().and_then(|v| v.parse().ok()).unwrap_or(0).min(100);
    let mut drop_rng: u64 = 0x9E37_79B9_7F4A_7C15;
    if fec_percent > 0 || drop_pct > 0 {
        info!(fec_percent, test_drop_percent = drop_pct, "video error correction");
    }
    let mut app_seen = false;
    let mut app_gone_since: Option<Instant> = None;
    let mut last_app_check = Instant::now();
    let mut idle_since = Instant::now();

    let mut pacer = if opts.event_pacing { FramePacer::event_driven(fps) } else { FramePacer::new(fps) };
    info!(pacing = if opts.event_pacing { "event" } else { "grid" }, "frame pacing");
    // Capture → encode wait of each encoded frame (what the pacer adds), per 5 s window.
    let (mut captured_at, mut win_hold_us): (Option<Instant>, Vec<u64>) = (None, Vec::new());
    let mut last_present_qpc = 0i64;
    let mut frame_id: u32 = 0;
    let mut scratch = Vec::with_capacity(proto::MAX_DATAGRAM);
    let mut last_info = Instant::now() - Duration::from_secs(10);
    let mut active_client: Option<SocketAddr> = None;

    // Periodic stats.
    let mut win_start = Instant::now();
    let (mut win_frames, mut win_bytes, mut win_keys, mut win_send_err) = (0u64, 0u64, 0u64, 0u64);
    let mut win_encode_us: Vec<u64> = Vec::new();
    let mut cadence = crate::cadence::Cadence::new(fps);
    let mut scaler: Option<veylith_capture::scale::Scaler> = None;
    let mut pointer_overlay: Option<veylith_capture::pointer::PointerOverlay> = None;

    let start = Instant::now();
    let reason = loop {
        if ctl.stop.load(Ordering::Acquire) {
            break EndReason::Requested;
        }
        if platform::stop_requested() {
            break EndReason::Interrupted;
        }
        if opts.seconds.is_some_and(|s| start.elapsed().as_secs_f64() >= s) {
            break EndReason::Duration;
        }
        if ctl.end_on_app_exit && last_app_check.elapsed() >= Duration::from_millis(500) {
            last_app_check = Instant::now();
            if tb.app_alive() {
                app_seen = true;
                app_gone_since = None;
            } else if app_seen && app_gone_since.get_or_insert_with(Instant::now).elapsed() >= Duration::from_secs(3) {
                info!("game exited; ending session");
                break EndReason::AppExited;
            }
        }
        if !ready && (tb.game_window_seen() || launch_started.elapsed() >= GAME_WINDOW_WAIT) {
            ready = true;
            if !tb.game_window_seen() {
                warn!("no game window after {GAME_WINDOW_WAIT:?}; streaming the display anyway");
            }
            info!(after_ms = launch_started.elapsed().as_millis() as u64, "game ready");
            (ctl.on_event)(Event::Ready);
        }
        let client = shared.client.lock().unwrap().filter(|(_, t)| t.elapsed() < CLIENT_TIMEOUT).map(|(a, _)| a);
        // The idle timeout only runs once the game is up (clients start media
        // on Streaming, and slow launchers must not be cut off).
        if client.is_some() || !ready {
            idle_since = Instant::now();
        } else if ctl.idle_timeout.is_some_and(|t| idle_since.elapsed() >= t) {
            info!("no client for {:?}; ending session", ctl.idle_timeout.unwrap());
            break EndReason::IdleTimeout;
        }
        if client != active_client {
            (ctl.on_event)(match client {
                Some(a) => Event::ClientConnected(a),
                None => Event::ClientLost,
            });
            match client {
                Some(a) => {
                    info!(client = %a, "streaming to client");
                    if let CodecChoice::Fixed(c) = opts.codec {
                        let bit = if c == Codec::Hevc { CODECS_HEVC } else { CODECS_H264 };
                        let client_codecs = shared.client_codecs.load(Ordering::Acquire);
                        if client_codecs & bit == 0 {
                            warn!(?c, client_codecs, "client does not advertise the forced codec; sending it anyway");
                        }
                    }
                }
                None => info!("client gone; pausing encode"),
            }
            active_client = client;
            rate.restart_grace(Instant::now(), shared.idr_requests.load(Ordering::Relaxed));
            last_info = Instant::now() - Duration::from_secs(10);
        }
        // Codec negotiation: (re)build the encoder when the current client
        // wants a different codec, then start it with an IDR.
        if active_client.is_some() {
            let client_codecs = shared.client_codecs.load(Ordering::Acquire);
            let want = opts.codec.resolve(client_codecs);
            if want != codec {
                info!(from = ?codec, to = ?want, client_codecs, "switching encoder codec for client");
                drop(encoder);
                encoder = make_encoder(tb.capture.device(), want, bitrate_bps)?;
                codec = want;
                shared.force_idr.store(true, Ordering::Release);
                last_info = Instant::now() - Duration::from_secs(10);
            }
        }

        // ADJUST from the client: new bitrate (encoder rebuilt, starts with an IDR) and/or sound route
        // (applied by the audio check below, which runs at once).
        let pending = ctl.adjust.lock().unwrap().take();
        if let Some(a) = pending {
            if let Some(mbps) = a.bitrate_mbps {
                let bps = (mbps * 1e6) as u64;
                rate.set_ceiling(bps, Instant::now());
                if bps != bitrate_bps {
                    info!(from_mbps = bitrate_bps as f64 / 1e6, to_mbps = mbps, "bitrate changed in session");
                    if let Err(e) = encoder.set_bitrate(bps) {
                        info!("live bitrate change not possible ({e}); rebuilding the encoder");
                        drop(encoder);
                        encoder = make_encoder(tb.capture.device(), codec, bps)?;
                        shared.force_idr.store(true, Ordering::Release);
                        last_info = Instant::now() - Duration::from_secs(10);
                    }
                    bitrate_bps = bps;
                }
            }
            if let Some(m) = a.monitor {
                match tb.switch_monitor(m as usize) {
                    Ok(true) => {
                        // The new capture has its own D3D11 device: rebuild what was made on the old one.
                        scaler = None;
                        pointer_overlay = None;
                        drop(encoder);
                        encoder = make_encoder(tb.capture.device(), codec, bitrate_bps)?;
                        shared.force_idr.store(true, Ordering::Release);
                    }
                    Ok(false) => {}
                    Err(e) => warn!("monitor switch failed: {e:#}"),
                }
            }
            if let Some(r) = a.audio.filter(|r| *r != route) {
                info!(from = ?route, to = ?r, "audio route changed in session");
                route = r;
                // Dropping the old SessionMute restores the PC's volume.
                host_mute = (route == AudioRoute::Tv).then(tv_mute);
                last_audio_check = Instant::now() - Duration::from_secs(2);
            }
        }

        tb.maintain();
        if last_audio_check.elapsed() >= Duration::from_secs(1) {
            last_audio_check = Instant::now();
            let want = target_for(&tb, route);
            if let Some((vol, pc_out)) = host_mute.as_mut() {
                let n = match audio_target {
                    Some(veylith_audio::LoopbackTarget::ProcessTree(pid)) => vol.mute_pids(&crate::platform::process_tree(pid)),
                    Some(veylith_audio::LoopbackTarget::AllExcept(me)) => vol.mute_all_except(me),
                    None => 0,
                };
                if n > 0 {
                    info!(n, "streamed sound set to 100 % in the mixer");
                }
                if pc_out.maintain() {
                    info!("muted the PC's output device (sound plays on the client only)");
                }
            }
            if want != audio_target {
                info!(from = ?audio_target, to = ?want, "audio source changed; restarting capture");
                drop(audio.take());
                audio_target = want;
                audio = want.and_then(|t| start_audio(t, link, shared, &audio_seq, opts.audio_opus));
            }
        }
        let timeout = pacer.wait_timeout(Instant::now(), Duration::from_millis(16));
        let decision = match tb.capture.next_frame(timeout.as_micros().div_ceil(1000) as u32)? {
            Some(f) => {
                last_present_qpc = f.present_qpc;
                captured_at = Some(Instant::now());
                sec_captured += 1;
                if active_client.is_some() {
                    cadence.on_capture((f.present_qpc as i128 * 1_000_000 / freq as i128) as i64, f.accumulated_frames);
                }
                pacer.on_frame(Instant::now())
            }
            None => pacer.on_idle(Instant::now()),
        };
        let Some(dest) = active_client else {
            if let Some(probe) = opts.client {
                if last_info.elapsed() >= Duration::from_millis(500) {
                    proto::encode(
                        &Message::StreamInfo {
                            width: mode.width as u16,
                            height: mode.height as u16,
                            fps: fps as u8,
                            codec: wire_codec(codec),
                            bitrate_kbps: (bitrate_bps / 1000) as u32,
                        },
                        &mut scratch,
                    );
                    let _ = link.send_to(&scratch, probe);
                    last_info = Instant::now();
                }
            }
            continue;
        };

        if last_info.elapsed() >= Duration::from_secs(1) {
            proto::encode(
                &Message::StreamInfo {
                    width: mode.width as u16,
                    height: mode.height as u16,
                    fps: fps as u8,
                    codec: wire_codec(codec),
                    bitrate_kbps: (bitrate_bps / 1000) as u32,
                },
                &mut scratch,
            );
            let _ = link.send_to(&scratch, dest);
            last_info = Instant::now();
        }

        // A pending IDR (new client, loss recovery) must not wait for new
        // content: on a static screen DWM delivers no frames, so re-encode
        // the last captured image as an IDR right away.
        let idr_pending = shared.force_idr.load(Ordering::Acquire);
        if decision != Decision::EncodeNow && !idr_pending {
            continue;
        }
        let Some(mut tex) = tb.capture.frame_texture().cloned() else { continue };
        // Desktop: draw the mouse pointer (not part of duplicated frames) into a copy of the frame.
        if tb.capture.tracks_pointer() {
            if pointer_overlay.is_none() {
                pointer_overlay = Some(veylith_capture::pointer::PointerOverlay::new(tb.capture.device())?);
            }
            let ov = pointer_overlay.as_mut().expect("overlay");
            tex = ov.compose(tb.capture.context(), &tex, tb.capture.pointer())?.clone();
        }
        // Capture larger than the stream (Desktop on a smaller client): scale on the GPU first.
        let cap_size = tb.capture.size();
        if cap_size != (mode.width, mode.height) {
            if scaler.as_ref().is_none_or(|s| s.in_size != cap_size) {
                let fit = veylith_capture::scale::fit_within(cap_size, (mode.width, mode.height));
                // The stream size was computed with the same fit (server.rs); rounding to even sizes can
                // differ by a pixel or two: scale to the stream size exactly in that case.
                let close = fit.0.abs_diff(mode.width) <= 4 && fit.1.abs_diff(mode.height) <= 4;
                // Games: always the stream size (a game may also switch the display to a smaller size).
                // Another shape or a smaller monitor (Desktop after a monitor switch): still the stream
                // size, stretched or enlarged; the encoder and the client keep their size.
                if !(close || game_session) {
                    info!(captured = ?cap_size, fit = ?fit, stream = %mode, "monitor does not fit the stream exactly; scaling to the stream size");
                }
                let target = (mode.width, mode.height);
                info!(from = ?cap_size, to = ?target, "scaling captured frames on the GPU");
                scaler = Some(veylith_capture::scale::Scaler::new(tb.capture.device(), tb.capture.context(), cap_size, target)?);
            }
            // A game that switched the display to another resolution while its window kept the old
            // size (e.g. MudRunner: display 2560x1440, window 1920x1080): stream the window only.
            let crop = if game_session { tb.game_crop().filter(|c| (c.2 - c.0, c.3 - c.1) != (cap_size.0 as i32, cap_size.1 as i32)) } else { None };
            if crop != crop_logged {
                info!(?crop, captured = ?cap_size, "display size differs from the session; streaming the game window area");
                crop_logged = crop;
            }
            tex = scaler.as_mut().expect("scaler").scale_region(&tex, crop)?.clone();
        }
        let encode_at = Instant::now();
        if let Some(c) = captured_at.take() {
            win_hold_us.push(encode_at.duration_since(c).as_micros() as u64);
        }
        pacer.mark_encoded(encode_at);
        cadence.on_encode(encode_at);
        let force_idr = shared.force_idr.swap(false, Ordering::AcqRel);
        if force_idr {
            let ms = shared.epoch.get_or_init(Instant::now).elapsed().as_millis().max(1) as u64;
            shared.last_forced_idr_ms.store(ms, Ordering::Release);
        }
        let pts = (last_present_qpc as i128 * 10_000_000 / freq as i128) as i64;
        encode_no += 1;
        let injected = fail_at.is_some_and(|n| encode_no >= n && encode_no < n + fail_count);
        let result = if injected {
            Err(veylith_encoder::EncoderError::Backend("test: injected encode failure".into()))
        } else {
            encoder.encode(&tex, pts, force_idr)
        };
        let ef = match result {
            Ok(ef) => ef,
            Err(e) => {
                let now = Instant::now();
                encode_failures.retain(|t| now.duration_since(*t) < Duration::from_secs(10));
                encode_failures.push(now);
                if encode_failures.len() >= 3 {
                    return Err(e.into());
                }
                warn!(error = %e, "encode failed; dropping the frame and rebuilding the encoder");
                // The fresh encoder starts with a keyframe, so the client resynchronises.
                encoder = make_encoder(tb.capture.device(), codec, bitrate_bps)?;
                continue;
            }
        };

        let mut flags = 0;
        if ef.keyframe {
            flags |= proto::FLAG_KEYFRAME;
        }
        if veylith_encoder::annexb::contains_parameter_sets(codec, &ef.data) {
            flags |= proto::FLAG_PARAMETER_SETS;
        }
        let ts_us = (last_present_qpc as i128 * 1_000_000 / freq as i128) as u64;
        let mut send = |d: &[u8]| {
            if drop_pct > 0 {
                drop_rng ^= drop_rng << 13;
                drop_rng ^= drop_rng >> 7;
                drop_rng ^= drop_rng << 17;
                if (drop_rng % 100) < drop_pct as u64 {
                    return Ok(());
                }
            }
            link.send_to(d, dest)
        };
        let sent = proto::fragment_frame_max(max_payload, frame_id, flags, wire_codec(codec), ts_us, &ef.data, &mut scratch, &mut send)
            .and_then(|_| proto::send_frame_fec(max_payload, fec_percent, frame_id, flags, wire_codec(codec), ts_us, &ef.data, &mut scratch, &mut send));
        if let Err(e) = sent {
            win_send_err += 1;
            tracing::debug!("send failed: {e}");
        }
        frame_id = frame_id.wrapping_add(1);

        sec_frames += 1;
        sec_bytes += ef.data.len() as u64;
        sec_encode_us += ef.encode_time.as_micros() as u64;
        sec_encode_max = sec_encode_max.max(ef.encode_time.as_micros() as u64);
        if sec_start.elapsed() >= Duration::from_secs(1) {
            let s = sec_start.elapsed().as_secs_f64();
            let now = Instant::now();
            if adaptive {
                if let Some(bps) = rate.step(now, shared.idr_requests.load(Ordering::Relaxed)) {
                    match encoder.set_bitrate(bps) {
                        Ok(()) => {
                            info!(mbps = bps as f64 / 1e6, max_mbps = rate.ceiling() as f64 / 1e6, "automatic bitrate");
                            bitrate_bps = bps;
                        }
                        Err(e) => {
                            warn!("automatic bitrate off: the encoder cannot change bitrate live ({e})");
                            adaptive = false;
                        }
                    }
                }
            }
            let x10 = |v: f64| (v * 10.0).round().clamp(0.0, u16::MAX as f64) as u16;
            let stats = proto::HostStats {
                game_fps_x10: x10(sec_captured as f64 / s),
                stream_fps_x10: x10(sec_frames as f64 / s),
                bitrate_kbps: (bitrate_bps / 1000) as u32,
                max_kbps: (rate.ceiling() / 1000) as u32,
                sent_kbps: (sec_bytes as f64 * 8.0 / s / 1000.0) as u32,
                encode_avg_x10ms: x10(sec_encode_us as f64 / sec_frames.max(1) as f64 / 1000.0),
                encode_max_x10ms: x10(sec_encode_max as f64 / 1000.0),
                flags: if adaptive { proto::HOST_STATS_ADAPTIVE } else { 0 },
            };
            scratch.clear();
            proto::encode(&Message::HostStats(stats), &mut scratch);
            let _ = link.send_to(&scratch, dest);
            sec_start = now;
            (sec_captured, sec_frames, sec_bytes, sec_encode_us, sec_encode_max) = (0, 0, 0, 0, 0);
        }

        win_frames += 1;
        win_bytes += ef.data.len() as u64;
        win_keys += ef.keyframe as u64;
        win_encode_us.push(ef.encode_time.as_micros() as u64);
        if win_start.elapsed() >= Duration::from_secs(5) {
            let s = win_start.elapsed().as_secs_f64();
            info!(
                ?codec,
                fps = format!("{:.1}", win_frames as f64 / s),
                mbps = format!("{:.2}", win_bytes as f64 * 8.0 / s / 1e6),
                keyframes = win_keys,
                encode_p50_us = pct(&mut win_encode_us, 0.5),
                encode_p99_us = pct(&mut win_encode_us, 0.99),
                idr_requests_total = shared.idr_requests.load(Ordering::Relaxed),
                idr_requests_ignored = shared.idr_requests_ignored.load(Ordering::Relaxed),
                send_errors = win_send_err,
                hold_avg_us = win_hold_us.iter().sum::<u64>() / win_hold_us.len().max(1) as u64,
                hold_p99_us = pct(&mut win_hold_us, 0.99),
                "stream stats"
            );
            win_hold_us.clear();
            let c = cadence.take();
            info!(
                captured = c.captured,
                folded = c.folded,
                present_p50_us = c.present_p50_us,
                present_p99_us = c.present_p99_us,
                encoded = c.encoded,
                empty_slots = c.empty_slots,
                dropped = c.dropped,
                pattern = c.pattern,
                "cadence (pattern: captured frames per encode slot; 1 ideal, 0 = repeat on client, 2+ = dropped)"
            );
            *ctl.live.lock().unwrap() = LiveStats {
                codec: format!("{codec:?}"),
                width: mode.width,
                height: mode.height,
                fps: win_frames as f64 / s,
                mbps: win_bytes as f64 * 8.0 / s / 1e6,
                encode_p50_ms: pct(&mut win_encode_us, 0.5) as f64 / 1000.0,
                encode_p99_ms: pct(&mut win_encode_us, 0.99) as f64 / 1000.0,
                keyframes: win_keys,
                idr_requests: shared.idr_requests.load(Ordering::Relaxed),
                client: active_client.map(|a| a.to_string()),
                controllers: shared.pads_active.load(Ordering::Relaxed),
            };
            win_start = Instant::now();
            (win_frames, win_bytes, win_keys, win_send_err) = (0, 0, 0, 0);
            win_encode_us.clear();
        }
    };
    drop(audio);
    drop(encoder);
    tb.finish()?;
    Ok(reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_negotiation() {
        assert_eq!(CodecChoice::Auto.resolve(0), Codec::H264);
        assert_eq!(CodecChoice::Auto.resolve(CODECS_H264), Codec::H264);
        assert_eq!(CodecChoice::Auto.resolve(CODECS_H264 | CODECS_HEVC), Codec::Hevc);
        assert_eq!(CodecChoice::Auto.resolve(CODECS_HEVC), Codec::Hevc);
        assert_eq!(CodecChoice::Fixed(Codec::H264).resolve(CODECS_HEVC), Codec::H264);
        assert_eq!(CodecChoice::Fixed(Codec::Hevc).resolve(CODECS_H264), Codec::Hevc);
        assert_eq!(wire_codec(Codec::Hevc), proto::CODEC_HEVC);
        assert_eq!(wire_codec(Codec::H264), proto::CODEC_H264);
    }
}

/// Starts process-loopback capture for `pid` sending AUDIO to the current
/// client. `seq` is shared across restarts so the client sees one continuous
/// sequence.
fn start_audio(
    target: veylith_audio::LoopbackTarget,
    link: &Arc<MediaLink>,
    shared: &Arc<Shared>,
    seq: &Arc<std::sync::atomic::AtomicU32>,
    opus: bool,
) -> Option<veylith_audio::AudioCapture> {
    let sock = Arc::clone(link);
    // Opus for clients that accept it (PROTOCOL.md AUDIO codec 1); a packet that fails to encode goes out as PCM.
    let mut encoder = opus
        .then(|| veylith_audio::opus::Encoder::new(veylith_audio::SAMPLE_RATE, veylith_audio::CHANNELS, veylith_audio::opus::DEFAULT_BITRATE))
        .and_then(|r| r.map_err(|e| warn!("Opus encoder unavailable, sending PCM: {e}")).ok());
    if encoder.is_some() {
        info!(kbps = veylith_audio::opus::DEFAULT_BITRATE / 1000, "audio codec Opus (5 ms frames)");
    }
    let mut opus_failed = false;
    let shared = Arc::clone(shared);
    let seq = Arc::clone(seq);
    let mut payload = Vec::with_capacity(1024);
    let mut datagram = Vec::with_capacity(proto::MAX_DATAGRAM);
    match veylith_audio::start_packetized_target(target, move |p| {
        let dest = shared.client.lock().unwrap().filter(|(_, t)| t.elapsed() < CLIENT_TIMEOUT).map(|(a, _)| a);
        let Some(dest) = dest else { return };
        let codec = match encoder.as_mut().map(|e| e.encode(p.samples, &mut payload)) {
            Some(Ok(_)) => proto::AUDIO_CODEC_OPUS,
            other => {
                if let Some(Err(e)) = other {
                    if !opus_failed {
                        warn!("Opus encode failed, sending PCM: {e}");
                        opus_failed = true;
                    }
                }
                proto::pcm_s16le_bytes(p.samples, &mut payload);
                proto::AUDIO_CODEC_PCM_S16LE
            }
        };
        proto::encode(
            &Message::Audio {
                seq: seq.fetch_add(1, Ordering::Relaxed),
                timestamp_us: p.timestamp_us,
                codec,
                channels: veylith_audio::CHANNELS as u8,
                sample_rate_div100: (veylith_audio::SAMPLE_RATE / 100) as u16,
                frames: (p.samples.len() / veylith_audio::CHANNELS) as u16,
                payload: &payload,
            },
            &mut datagram,
        );
        let _ = sock.send_to(&datagram, dest);
    }) {
        Ok(a) => {
            info!(?target, "audio capture started");
            Some(a)
        }
        Err(e) => {
            warn!(?target, "audio disabled: {e}");
            None
        }
    }
}
