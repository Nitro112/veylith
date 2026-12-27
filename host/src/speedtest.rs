//! Connection speed test (control `SPEEDTEST`, PROTOCOL.md §7).
//!
//! The host sends sealed filler datagrams of the same size as video fragments
//! to the client at rising rates, so the client measures the path a real
//! stream takes: switch, Wi-Fi or VPN, its receive thread and its AES-GCM.
//! The client's first authenticated datagram tells the host where to send
//! (as for streams); nothing else from the client is trusted.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use veylith_protocol::{MAGIC, MAX_DATAGRAM, MSG_SPEEDTEST, MSG_SPEEDTEST_END, VERSION};
use veylith_session_security::media;
use tracing::{info, warn};

use veylith_session_security::media_link::{MediaLink, Pacer, RecvStats, DEFAULT_PACE_BURST};

/// Send rates, Mbit/s on the wire (IP/UDP headers included).
pub const STEPS_MBPS: &[u32] = &[10, 20, 40, 60, 80, 100, 150, 200];
pub const STEP_MS: u32 = 500;
/// Pause after each step so queues drain and steps do not overlap.
const GAP: Duration = Duration::from_millis(150);
/// How long the end report is repeated.
const END_REPEAT: Duration = Duration::from_secs(3);
/// How long to wait for the client's first datagram.
const CLIENT_WAIT: Duration = Duration::from_secs(5);

/// Plaintext size so the sealed datagram is exactly [MAX_DATAGRAM].
fn filler_len() -> usize {
    MAX_DATAGRAM - media::OVERHEAD
}

fn header(ty: u8, out: &mut Vec<u8>) {
    out.clear();
    out.extend_from_slice(&MAGIC.to_be_bytes());
    out.push(VERSION);
    out.push(ty);
}

/// Waits for the client, runs every step, sends the end report. Returns the
/// datagrams sent per step.
pub fn run(link: &MediaLink) -> anyhow::Result<Vec<u32>> {
    link.socket().set_read_timeout(Some(Duration::from_millis(200)))?;
    let dest = wait_for_client(link)?;
    info!(%dest, "speed test: client reached; sending");
    let mut buf = Vec::with_capacity(MAX_DATAGRAM);
    let mut sent = Vec::with_capacity(STEPS_MBPS.len());
    for (step, &mbps) in STEPS_MBPS.iter().enumerate() {
        let mut pacer = Pacer::new(mbps as f64, DEFAULT_PACE_BURST);
        let end = Instant::now() + Duration::from_millis(STEP_MS as u64);
        let mut n: u32 = 0;
        let mut errors = 0u32;
        while Instant::now() < end {
            header(MSG_SPEEDTEST, &mut buf);
            buf.push(step as u8);
            buf.extend_from_slice(&n.to_be_bytes());
            buf.resize(filler_len(), 0);
            pacer.take(MAX_DATAGRAM + 28); // + IPv4/UDP headers, as stream pacing counts
            match link.send_to(&buf, dest) {
                Ok(()) => n += 1,
                Err(_) => errors += 1,
            }
        }
        if errors > 0 {
            warn!(step, mbps, errors, "speed test: send errors");
        }
        sent.push(n);
        std::thread::sleep(GAP);
    }
    header(MSG_SPEEDTEST_END, &mut buf);
    buf.push(sent.len() as u8);
    for n in &sent {
        buf.extend_from_slice(&n.to_be_bytes());
    }
    // A slow path (phone hotspot, Tailscale relay) can still be draining the
    // fastest steps, dropping whatever arrives meanwhile: repeat the report
    // for END_REPEAT so one copy lands after the queue has emptied.
    let end_at = Instant::now() + END_REPEAT;
    while Instant::now() < end_at {
        let _ = link.send_to(&buf, dest);
        std::thread::sleep(Duration::from_millis(100));
    }
    info!(?sent, "speed test finished");
    Ok(sent)
}

fn wait_for_client(link: &MediaLink) -> anyhow::Result<SocketAddr> {
    let deadline = Instant::now() + CLIENT_WAIT;
    let mut buf = [0u8; 2048];
    let mut stats = RecvStats::default();
    while Instant::now() < deadline {
        match link.recv(&mut buf, &mut stats) {
            Ok(Some((_, from))) => return Ok(from),
            Ok(None) => {}
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
            // Windows reports ICMP port-unreachable from earlier sends as a receive error; keep waiting.
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
            Err(e) => return Err(e.into()),
        }
    }
    anyhow::bail!("no datagram from the client within {CLIENT_WAIT:?} (rejected: {})", stats.rejected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use veylith_session_security::media_link::Role;
    use veylith_session_security::media::SessionKey;
    use std::net::UdpSocket;

    #[test]
    fn sends_steps_and_end_report_over_sealed_link() {
        let key = SessionKey::generate().unwrap();
        let hs = UdpSocket::bind("127.0.0.1:0").unwrap();
        let cs = UdpSocket::bind("127.0.0.1:0").unwrap();
        let haddr = hs.local_addr().unwrap();
        let host = MediaLink::sealed(hs, &key, 9, Role::Host);
        let client = MediaLink::sealed(cs, &key, 9, Role::Client);
        let t = std::thread::spawn(move || run(&host).unwrap());
        let mut hello = Vec::new();
        header(0x01, &mut hello); // HELLO
        client.send_to(&hello, haddr).unwrap();
        client.socket().set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut buf = [0u8; 2048];
        let mut stats = RecvStats::default();
        let mut got = vec![0u32; STEPS_MBPS.len()];
        let report = loop {
            let Some((d, _)) = client.recv(&mut buf, &mut stats).unwrap() else { continue };
            assert_eq!(&d[..2], &MAGIC.to_be_bytes());
            match d[3] {
                MSG_SPEEDTEST => {
                    assert_eq!(d.len() + media::OVERHEAD, MAX_DATAGRAM);
                    got[d[4] as usize] += 1;
                }
                MSG_SPEEDTEST_END => break d[5..].chunks(4).map(|c| u32::from_be_bytes(c.try_into().unwrap())).collect::<Vec<_>>(),
                t => panic!("unexpected type {t}"),
            }
        };
        let sent = t.join().unwrap();
        assert_eq!(report, sent);
        // ~rate × 0.5 s / 1428 B on the wire: 10 Mbit/s ≈ 437 datagrams.
        assert!((400..=480).contains(&sent[0]), "{sent:?}");
        assert!(got.iter().zip(&sent).all(|(g, s)| g <= s));
    }
}
