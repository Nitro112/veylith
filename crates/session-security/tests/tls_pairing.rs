//! End-to-end over 127.0.0.1: TLS 1.3 mutual auth with fresh identities,
//! PIN pairing over framed messages, then reconnect and authorise by the
//! pinned fingerprints. The host loop here is a minimal model of what
//! `veylith-host` must do (pairing messages only for unpaired clients).

use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use veylith_session_security::devices::PairedDevices;
use veylith_session_security::framing::{
    read_message, write_message, ControlMessage as M, Envelope, ErrorReply, FrameError, Hello,
    HelloOk, PairAccepted, PairFailed, PairOk, PairRequest, Ping, Pong, Sender,
};
use veylith_session_security::pairing::{ClientPairing, HostPairing, Pin, PinManager, Step, ROUNDS};
use veylith_session_security::{tls, Fingerprint, Identity};

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("gs-sec-it-{tag}-{}-{nanos}", std::process::id()))
}

#[derive(Debug, PartialEq, Eq)]
enum HostOutcome {
    Paired(Fingerprint),
    PairingFailed(Fingerprint),
    Unauthorized(Fingerprint),
    /// Authorised session ended normally; carries the client fingerprint.
    Session(Fingerprint),
}

struct Host {
    identity: Identity,
    pins: Mutex<PinManager>,
    devices: Mutex<PairedDevices>,
    pin_display: mpsc::Sender<Pin>,
}

impl Host {
    /// Serves one connection (blocking) and reports what happened.
    fn serve(&self, tcp: TcpStream) -> HostOutcome {
        tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let cfg = tls::server_config(&self.identity).unwrap();
        let mut s = tls::accept(&cfg, tcp).expect("handshake");
        let client = tls::peer_fingerprint(&s.conn).expect("client cert");
        let mut pairing: Option<(HostPairing, String)> = None;
        loop {
            let env = match read_message(&mut s, Sender::Client) {
                Ok(e) => e,
                Err(FrameError::Decode(e)) => {
                    write_message(&mut s, &e.to_error_reply()).unwrap();
                    continue;
                }
                Err(_) => return HostOutcome::Session(client), // EOF
            };
            let paired = self.devices.lock().unwrap().contains(&client);
            if !paired && !env.message.is_pairing() {
                let reply = M::Error(ErrorReply {
                    code: "unauthorized".into(),
                    message: "device is not paired".into(),
                });
                write_message(&mut s, &Envelope::new(env.id, reply)).unwrap();
                return HostOutcome::Unauthorized(client);
            }
            match env.message {
                M::PairRequest(PairRequest { name }) => {
                    match self.pins.lock().unwrap().issue(Instant::now()) {
                        Ok(issued) => {
                            // "Show" the PIN on the host screen.
                            self.pin_display.send(issued.pin).unwrap();
                            pairing = Some((
                                HostPairing::new(
                                    self.identity.fingerprint(),
                                    client,
                                    issued.pin,
                                    issued.expires_at,
                                ),
                                name,
                            ));
                            let ack = M::PairAccepted(PairAccepted { expires_in_s: 120, rounds: ROUNDS });
                            write_message(&mut s, &Envelope::new(env.id, ack)).unwrap();
                        }
                        Err(e) => {
                            let f = M::PairFailed(PairFailed { reason: e.to_string() });
                            write_message(&mut s, &Envelope::new(env.id, f)).unwrap();
                            return HostOutcome::PairingFailed(client);
                        }
                    }
                }
                m if m.is_pairing() => {
                    let Some((hp, name)) = pairing.as_mut() else {
                        return HostOutcome::PairingFailed(client);
                    };
                    match hp.handle(&m, Instant::now()) {
                        Ok(Step::Send(out)) => write_message(&mut s, &Envelope::new(None, out)).unwrap(),
                        Ok(Step::Done) => {
                            self.devices.lock().unwrap().add(client, name).unwrap();
                            self.pins.lock().unwrap().finish(true);
                            let ok = M::PairOk(PairOk { host_name: Some("test-host".into()) });
                            write_message(&mut s, &Envelope::new(None, ok)).unwrap();
                            return HostOutcome::Paired(client);
                        }
                        Err(e) => {
                            self.pins.lock().unwrap().finish(false);
                            if let Some(out) = e.to_message() {
                                let _ = write_message(&mut s, &Envelope::new(None, out));
                            }
                            return HostOutcome::PairingFailed(client);
                        }
                    }
                }
                M::Hello(h) => {
                    assert_eq!(h.client_name, "Test TV");
                    let ok = M::HelloOk(HelloOk { host_name: "test-host".into(), protocol: 1, mac: None, tailscale: None, features: vec![] });
                    write_message(&mut s, &Envelope::new(env.id, ok)).unwrap();
                }
                M::Ping(Ping { t }) => {
                    let pong = M::Pong(Pong { t, host_t: 1 });
                    write_message(&mut s, &Envelope::new(env.id, pong)).unwrap();
                }
                M::Stop => {
                    s.conn.send_close_notify();
                    let _ = s.conn.complete_io(&mut s.sock);
                    return HostOutcome::Session(client);
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }
}

struct Fixture {
    host: Arc<Host>,
    addr: std::net::SocketAddr,
    outcomes: mpsc::Receiver<HostOutcome>,
    pins: mpsc::Receiver<Pin>,
    dirs: Vec<PathBuf>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for d in &self.dirs {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

fn start_host(connections: usize) -> Fixture {
    let host_dir = temp_dir("host");
    let identity = Identity::load_or_create(&host_dir.join("identity"), "test host").unwrap();
    let devices = PairedDevices::load(host_dir.join("paired.json")).unwrap();
    let (pin_tx, pin_rx) = mpsc::channel();
    let host = Arc::new(Host {
        identity,
        pins: Mutex::new(PinManager::new()),
        devices: Mutex::new(devices),
        pin_display: pin_tx,
    });
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (out_tx, out_rx) = mpsc::channel();
    let h = host.clone();
    thread::spawn(move || {
        for _ in 0..connections {
            let (tcp, _) = listener.accept().unwrap();
            let _ = out_tx.send(h.serve(tcp));
        }
    });
    Fixture {
        host,
        addr,
        outcomes: out_rx,
        pins: pin_rx,
        dirs: vec![host_dir],
    }
}

fn connect(f: &Fixture, id: &Identity) -> (tls::ClientStream, Fingerprint) {
    let tcp = TcpStream::connect(f.addr).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let cfg = tls::client_config(id).unwrap();
    let s = tls::connect(&cfg, tcp).unwrap();
    let host_fp = tls::peer_fingerprint(&s.conn).expect("server cert");
    (s, host_fp)
}

fn recv(s: &mut tls::ClientStream) -> Envelope {
    read_message(s, Sender::Host).unwrap()
}

/// Client side of pairing; `typed_pin` maps the PIN shown on the host to
/// what the user types. Returns `Ok(host_fp)` when paired.
fn client_pair(
    f: &Fixture,
    id: &Identity,
    typed_pin: impl Fn(Pin) -> Pin,
) -> Result<Fingerprint, String> {
    let (mut s, host_fp) = connect(f, id);
    let req = M::PairRequest(PairRequest { name: "Test TV".into() });
    write_message(&mut s, &Envelope::new(Some(1), req)).unwrap();
    let ack = recv(&mut s);
    assert_eq!(ack.id, Some(1));
    match ack.message {
        M::PairAccepted(a) => assert_eq!((a.expires_in_s, a.rounds), (120, 20)),
        other => return Err(format!("not accepted: {other:?}")),
    }
    let shown = f.pins.recv_timeout(Duration::from_secs(5)).unwrap();
    let mut cp = ClientPairing::new(id.fingerprint(), host_fp, typed_pin(shown));
    let first = cp.start().unwrap();
    write_message(&mut s, &Envelope::new(None, first)).unwrap();
    loop {
        let msg = recv(&mut s).message;
        match cp.handle(&msg) {
            Ok(Step::Send(out)) => write_message(&mut s, &Envelope::new(None, out)).unwrap(),
            Ok(Step::Done) => return Ok(cp.host_fingerprint()),
            Err(e) => {
                if let Some(out) = e.to_message() {
                    let _ = write_message(&mut s, &Envelope::new(None, out));
                }
                return Err(e.to_string());
            }
        }
    }
}

#[test]
fn tls_pairing_then_reconnect_with_pinned_fingerprints() {
    let mut f = start_host(3);
    let client_dir = temp_dir("client");
    f.dirs.push(client_dir.clone());
    let client_id = Identity::load_or_create(&client_dir.join("identity"), "Test TV").unwrap();
    let mut pinned_hosts = PairedDevices::load(client_dir.join("pinned_hosts.json")).unwrap();

    // 1. Pairing with the correct PIN.
    let host_fp = client_pair(&f, &client_id, |p| p).expect("pairing");
    assert_eq!(host_fp, f.host.identity.fingerprint());
    pinned_hosts.add(host_fp, "test-host").unwrap();
    assert_eq!(
        f.outcomes.recv_timeout(Duration::from_secs(10)).unwrap(),
        HostOutcome::Paired(client_id.fingerprint())
    );
    assert!(f.host.devices.lock().unwrap().contains(&client_id.fingerprint()));
    assert_eq!(f.host.pins.lock().unwrap().failures(), 0);
    // Persisted on disk on both sides.
    let host_store = PairedDevices::load(f.host.devices.lock().unwrap().path()).unwrap();
    assert_eq!(host_store.get(&client_id.fingerprint()).unwrap().name, "Test TV");

    // 2. Reconnect with identities reloaded from disk: both sides see the
    //    pinned fingerprints and the session is authorised.
    let client_id = Identity::load(&client_dir.join("identity")).unwrap();
    let pinned_hosts = PairedDevices::load(client_dir.join("pinned_hosts.json")).unwrap();
    let (mut s, seen_host) = connect(&f, &client_id);
    assert!(pinned_hosts.contains(&seen_host), "client: host fingerprint is pinned");
    let hello = M::Hello(Hello {
        client_name: "Test TV".into(),
        codecs: vec!["h264".into(), "hevc".into()],
        max_width: 1920,
        max_height: 1080,
        max_fps: 60,
        audio: vec!["pcm".into()],
        features: vec![],
    });
    write_message(&mut s, &Envelope::new(Some(10), hello)).unwrap();
    let r = recv(&mut s);
    assert_eq!(r.id, Some(10));
    assert!(matches!(r.message, M::HelloOk(HelloOk { protocol: 1, .. })));
    write_message(&mut s, &Envelope::new(Some(11), M::Ping(Ping { t: 5 }))).unwrap();
    assert_eq!(recv(&mut s).message, M::Pong(Pong { t: 5, host_t: 1 }));
    // Unknown type → ERROR with the echoed id, connection stays usable.
    veylith_session_security::framing::write_frame(&mut s, br#"{"type":"RUN_COMMAND","id":12}"#).unwrap();
    let r = recv(&mut s);
    assert_eq!(r.id, Some(12));
    assert!(matches!(r.message, M::Error(ref e) if e.code == "unknown_type"));
    write_message(&mut s, &Envelope::new(Some(13), M::Stop)).unwrap();
    assert_eq!(
        f.outcomes.recv_timeout(Duration::from_secs(10)).unwrap(),
        HostOutcome::Session(client_id.fingerprint())
    );
    drop(s);

    // 3. A different (unpaired) client is refused for session messages.
    let stranger = Identity::generate("stranger").unwrap();
    let (mut s, _) = connect(&f, &stranger);
    write_message(&mut s, &Envelope::new(Some(1), M::Ping(Ping { t: 1 }))).unwrap();
    let r = recv(&mut s);
    assert!(matches!(r.message, M::Error(ref e) if e.code == "unauthorized"));
    assert_eq!(
        f.outcomes.recv_timeout(Duration::from_secs(10)).unwrap(),
        HostOutcome::Unauthorized(stranger.fingerprint())
    );
}

#[test]
fn wrong_pin_over_tls_fails_both_sides_and_counts_attempt() {
    let f = start_host(2);
    let client_id = Identity::generate("Test TV").unwrap();
    // User mistypes the last digit.
    let err = client_pair(&f, &client_id, |p| Pin::from_value((p.value() + 1) % 1_000_000).unwrap())
        .expect_err("must fail");
    assert!(err.contains("peer reported failure"), "{err}");
    assert_eq!(
        f.outcomes.recv_timeout(Duration::from_secs(10)).unwrap(),
        HostOutcome::PairingFailed(client_id.fingerprint())
    );
    assert!(!f.host.devices.lock().unwrap().contains(&client_id.fingerprint()));
    assert_eq!(f.host.pins.lock().unwrap().failures(), 1);

    // Still unpaired afterwards.
    let (mut s, _) = connect(&f, &client_id);
    write_message(&mut s, &Envelope::new(Some(1), M::Ping(Ping { t: 1 }))).unwrap();
    assert!(matches!(recv(&mut s).message, M::Error(ref e) if e.code == "unauthorized"));
}

#[test]
fn both_peers_see_each_others_certificates() {
    let server_id = Identity::generate("h").unwrap();
    let client_id = Identity::generate("c").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let scfg = tls::server_config(&server_id).unwrap();
    let t = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut s = tls::accept(&scfg, tcp).unwrap();
        let fp = tls::peer_fingerprint(&s.conn).unwrap();
        assert_eq!(s.conn.protocol_version(), Some(rustls_version_tls13()));
        // Echo one frame so the client sees the handshake fully accepted.
        let env = read_message(&mut s, Sender::Client).unwrap();
        write_message(&mut s, &Envelope::new(env.id, M::Pong(Pong { t: 0, host_t: 0 }))).unwrap();
        fp
    });
    let tcp = TcpStream::connect(addr).unwrap();
    let mut s = tls::connect(&tls::client_config(&client_id).unwrap(), tcp).unwrap();
    assert_eq!(tls::peer_fingerprint(&s.conn), Some(server_id.fingerprint()));
    write_message(&mut s, &Envelope::new(Some(1), M::Ping(Ping { t: 0 }))).unwrap();
    assert_eq!(recv(&mut s).id, Some(1));
    assert_eq!(t.join().unwrap(), client_id.fingerprint());
}

fn rustls_version_tls13() -> rustls::ProtocolVersion {
    rustls::ProtocolVersion::TLSv1_3
}
