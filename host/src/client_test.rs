//! `veylith-host client-test`: a protocol v1 client for testing `veylith-host serve`
//! without a TV (same flow the Android client implements):
//! TLS 1.3 with a client certificate, PIN pairing on first use (host
//! fingerprint pinned afterwards), HELLO, LIBRARY, ARTWORK, LAUNCH, sealed
//! media reception (via `recv_test`), STOP, wait for Idle.

use std::io::Write;
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use veylith_session_security::framing::{
    ArtworkKind, ArtworkRequest, ControlMessage as M, Envelope, Hello, Launch, PairRequest, Ping, Sender,
    SessionState, read_message, write_message,
};
use veylith_session_security::media::SessionKey;
use veylith_session_security::pairing::{ClientPairing, Pin, Step};
use veylith_session_security::{Fingerprint, Identity, tls};

use veylith_session_security::media_link::{MediaLink, Role};
use crate::recv_test;

pub struct Options {
    pub host: SocketAddr,
    pub identity_dir: PathBuf,
    pub pair: bool,
    /// File the PIN is read from (polled up to 120 s); else stdin.
    pub pin_file: Option<PathBuf>,
    pub game: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub hevc: bool,
    /// LAUNCH `audio`: "tv", "pc" or "both".
    pub audio: String,
    pub seconds: f64,
    pub out: PathBuf,
    pub input_test: bool,
    /// Stop after LIBRARY/ARTWORK (no launch).
    pub no_launch: bool,
    /// Exit after receiving without sending STOP (tests host idle timeout).
    pub no_stop: bool,
    /// ADJUST sent once, about 5 s into reception.
    pub adjust: Option<veylith_session_security::framing::Adjust>,
    /// LAUNCH `adaptive_bitrate`.
    pub adaptive: bool,
    /// Drop every Nth video datagram (simulated loss; 0 = none).
    pub drop_every: u64,
    /// INPUT_TEXT to type (Desktop sessions).
    pub type_text: Option<String>,
    /// Send POWER with this action after HELLO, print the answer and exit (tests the host's refusal;
    /// with "Shut down from paired devices" on, the PC really shuts down).
    pub power: Option<String>,
}

struct Client {
    s: tls::ClientStream,
    next_id: u64,
}

impl Client {
    fn request(&mut self, m: M) -> Result<M> {
        self.next_id += 1;
        let id = self.next_id;
        write_message(&mut self.s, &Envelope::new(Some(id), m))?;
        loop {
            let env = read_message(&mut self.s, Sender::Host)?;
            if env.id == Some(id) {
                if let M::Error(e) = &env.message {
                    bail!("host error {}: {}", e.code, e.message);
                }
                return Ok(env.message);
            }
            println!("  (push) {:?}", env.message);
        }
    }

    fn send(&mut self, m: M) -> Result<()> {
        write_message(&mut self.s, &Envelope::new(None, m))?;
        Ok(())
    }

    fn recv(&mut self) -> Result<M> {
        Ok(read_message(&mut self.s, Sender::Host)?.message)
    }
}

fn read_pin(opts: &Options) -> Result<Pin> {
    let text = match &opts.pin_file {
        Some(p) => {
            println!("waiting for the PIN in {}", p.display());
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
            print!("PIN shown on the host: ");
            std::io::stdout().flush()?;
            let mut t = String::new();
            std::io::stdin().read_line(&mut t)?;
            t
        }
    };
    Pin::parse(text.trim()).context("PIN must be 6 digits")
}

pub fn run(opts: &Options) -> Result<()> {
    let identity = Identity::load_or_create(&opts.identity_dir, "Veylith test client")?;
    let pinned_path = opts.identity_dir.join("host-fingerprint.txt");
    let pinned = std::fs::read_to_string(&pinned_path).ok().and_then(|t| Fingerprint::from_hex(t.trim()));
    println!("client fingerprint {}", identity.fingerprint().short());

    let tcp = TcpStream::connect_timeout(&opts.host, Duration::from_secs(5))?;
    tcp.set_read_timeout(Some(Duration::from_secs(150)))?;
    let cfg = tls::client_config(&identity)?;
    let s = tls::connect(&cfg, tcp).context("TLS handshake")?;
    let host_fp = tls::peer_fingerprint(&s.conn).context("host sent no certificate")?;
    let mut c = Client { s, next_id: 0 };
    println!("connected, TLS {:?}, host fingerprint {}", c.s.conn.protocol_version(), host_fp.short());

    match pinned {
        Some(p) if p == host_fp => println!("host fingerprint matches the pinned one"),
        Some(_) => bail!("HOST FINGERPRINT CHANGED: refusing to talk to this host (re-pair deliberately by deleting {})", pinned_path.display()),
        None if !opts.pair => bail!("no pinned host; run with --pair first"),
        None => {
            let ack = c.request(M::PairRequest(PairRequest { name: "client-test".into() }))?;
            let M::PairAccepted(a) = ack else { bail!("pairing refused: {ack:?}") };
            println!("pairing accepted ({} rounds, PIN valid {} s)", a.rounds, a.expires_in_s);
            let pin = read_pin(opts)?;
            let t = Instant::now();
            let mut p = ClientPairing::new(identity.fingerprint(), host_fp, pin);
            c.send(p.start()?)?;
            loop {
                let m = c.recv()?;
                match p.handle(&m) {
                    Ok(Step::Send(out)) => c.send(out)?,
                    Ok(Step::Done) => break,
                    Err(e) => bail!("pairing failed: {e}"),
                }
            }
            std::fs::write(&pinned_path, host_fp.to_hex())?;
            println!("paired in {:?}; host fingerprint pinned", t.elapsed());
        }
    }

    let codecs = if opts.hevc { vec!["h264".into(), "hevc".into()] } else { vec!["h264".into()] };
    let ok = c.request(M::Hello(Hello {
        client_name: "client-test".into(),
        codecs,
        max_width: 3840,
        max_height: 2160,
        max_fps: 240,
        audio: if std::env::var_os("VEYLITH_TEST_PCM").is_some() { vec!["pcm".into()] } else { vec!["pcm".into(), "opus".into()] },
                features: vec![veylith_session_security::framing::FEATURE_FEC.into()],
    }))?;
    println!("{ok:?}");
    if let Some(action) = &opts.power {
        match c.request(M::Power(veylith_session_security::framing::Power { action: action.clone() })) {
            Ok(r) => println!("POWER {action} -> {r:?}"),
            Err(e) => println!("POWER {action} -> refused: {e}"),
        }
        return Ok(());
    }
    let t = Instant::now();
    let M::Pong(_) = c.request(M::Ping(Ping { t: 1 }))? else { bail!("expected PONG") };
    println!("control RTT {:?}", t.elapsed());

    let M::Library(lib) = c.request(M::LibraryRequest)? else { bail!("expected LIBRARY") };
    println!("library: {} games", lib.games.len());
    for g in &lib.games {
        println!("  {:<24} {:<36} cover={} hero={}", g.id, g.title, g.has_cover, g.has_hero);
    }
    if let Some(g) = lib.games.iter().find(|g| g.has_cover) {
        let t = Instant::now();
        let M::Artwork(a) = c.request(M::ArtworkRequest(ArtworkRequest { game_id: g.id.clone(), kind: ArtworkKind::Cover }))?
        else {
            bail!("expected ARTWORK")
        };
        println!("artwork {} cover: {} ({} base64 chars) in {:?}", g.id, a.mime, a.data_b64.len(), t.elapsed());
    }
    if opts.no_launch {
        return Ok(());
    }

    let launch = Launch {
        game_id: opts.game.clone(),
        width: opts.width,
        height: opts.height,
        fps: opts.fps,
        bitrate_kbps: opts.bitrate_kbps,
        audio: opts.audio.clone(),
        adaptive_bitrate: opts.adaptive,
    };
    let t = Instant::now();
    let M::Session(sess) = c.request(M::Launch(launch))? else { bail!("expected SESSION") };
    println!("SESSION {:?} codec={:?} {}x{}@{}", sess.state, sess.codec, sess.width.unwrap_or(0), sess.height.unwrap_or(0), sess.fps.unwrap_or(0));
    let key = SessionKey::from_b64(sess.key_b64.as_deref().context("no key")?).context("bad key")?;
    let sid = sess.session_id.context("no session id")?;
    let media = SocketAddr::new(opts.host.ip(), sess.media_port.context("no media port")?);

    // Wait for Streaming (display + game up) while the control channel
    // reports progress.
    c.s.sock.set_read_timeout(Some(Duration::from_secs(330)))?;
    loop {
        match c.recv()? {
            M::Session(s) => {
                println!("  state {:?} after {:?}{}", s.state, t.elapsed(), s.error.map(|e| format!(" error: {e}")).unwrap_or_default());
                match s.state {
                    SessionState::Streaming => break,
                    SessionState::Error | SessionState::Idle => bail!("session did not start"),
                    _ => {}
                }
            }
            other => println!("  (push) {other:?}"),
        }
    }

    // Keep the control channel alive (PING every 5 s) while receiving media.
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let control_thread = {
        let done = std::sync::Arc::clone(&done);
        let mut adjust = opts.adjust.clone();
        std::thread::spawn(move || -> Result<Client> {
            while !done.load(std::sync::atomic::Ordering::Acquire) {
                c.request(M::Ping(Ping { t: 2 }))?;
                for _ in 0..50 {
                    if done.load(std::sync::atomic::Ordering::Acquire) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                if let Some(a) = adjust.take() {
                    let r = c.request(M::Adjust(a))?;
                    println!("ADJUST -> {r:?}");
                }
            }
            Ok(c)
        })
    };
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    let link = MediaLink::sealed(socket, &key, sid, Role::Client);
    recv_test::run_with(
        &recv_test::Options {
            host: media,
            seconds: opts.seconds,
            out: opts.out.clone(),
            drop_every: opts.drop_every,
            input_test: opts.input_test,
            type_text: opts.type_text.clone(),
        },
        &link,
    )?;
    done.store(true, std::sync::atomic::Ordering::Release);
    if opts.no_stop {
        println!("exiting without STOP (--no-stop)");
        std::process::exit(0);
    }
    let mut c = control_thread.join().map_err(|_| anyhow::anyhow!("control thread panicked"))??;
    c.s.sock.set_read_timeout(Some(Duration::from_secs(30)))?;

    let t = Instant::now();
    let r = c.request(M::Stop)?;
    println!("STOP -> {r:?}");
    loop {
        match c.recv()? {
            M::Session(s) if s.state == SessionState::Idle => {
                println!("host idle again after {:?} (game closed, display removed)", t.elapsed());
                break;
            }
            M::Session(s) => println!("  state {:?}", s.state),
            other => println!("  (push) {other:?}"),
        }
    }
    Ok(())
}
