//! UDP media transport: plain (Dev stream v0, insecure) or sealed
//! (PROTOCOL.md v1 §4: AES-128-GCM, per-session key, replay window).
//!
//! The streaming code builds v0 datagrams and hands them to
//! [`MediaLink::send_to`]; received datagrams come back from
//! [`MediaLink::recv`] already opened. With a sealed link, datagrams that
//! fail authentication (wrong key/session/direction, tampered, replayed)
//! are dropped here, so a peer address is only ever learned from an
//! authenticated datagram.

use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::media::{self, Direction, Opener, Sealer, SessionKey};

/// Which end of the session this link is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Host,
    Client,
}

struct Sealed {
    sealer: Mutex<(Sealer, Vec<u8>)>,
    opener: Mutex<Opener>,
}

/// Send pacing (token bucket). Unpaced, a 1 Gbit/s PC sends a frame's
/// datagrams back to back; a switch feeding a 100 Mbit/s TV port overflows
/// and drops packets (observed: Philips MT5887 eth0 = 100 Mbit/s, ~15 %
/// loss in Flight Simulator, measured). Pacing below the slowest link
/// keeps bursts within switch buffers.
pub struct Pacer {
    bytes_per_sec: f64,
    burst: f64,
    tokens: f64,
    last: Instant,
}

impl Pacer {
    pub fn new(mbit_per_sec: f64, burst_bytes: usize) -> Self {
        Self { bytes_per_sec: mbit_per_sec * 1e6 / 8.0, burst: burst_bytes as f64, tokens: burst_bytes as f64, last: Instant::now() }
    }

    /// Blocks until `n` bytes may be sent.
    pub fn take(&mut self, n: usize) {
        loop {
            let now = Instant::now();
            self.tokens = (self.tokens + now.duration_since(self.last).as_secs_f64() * self.bytes_per_sec).min(self.burst);
            self.last = now;
            if self.tokens >= n as f64 {
                self.tokens -= n as f64;
                return;
            }
            let wait = (n as f64 - self.tokens) / self.bytes_per_sec;
            if wait > 0.002 {
                std::thread::sleep(Duration::from_secs_f64(wait - 0.001));
            } else {
                std::hint::spin_loop();
            }
        }
    }
}

/// Default pacing: 80 Mbit/s with a 16 KiB burst (fits a 100 Mbit/s link).
pub const DEFAULT_PACE_MBPS: f64 = 80.0;
pub const DEFAULT_PACE_BURST: usize = 16 * 1024;

pub struct MediaLink {
    socket: UdpSocket,
    sealed: Option<Sealed>,
    pacer: Option<Mutex<Pacer>>,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct RecvStats {
    pub rejected: u64,
}

impl MediaLink {
    /// Unencrypted Dev stream v0 (`--insecure-dev-stream` only).
    pub fn plain(socket: UdpSocket) -> Self {
        Self { socket, sealed: None, pacer: None }
    }

    /// Enables send pacing (`mbps` ≤ 0 disables it).
    pub fn with_pacing(mut self, mbps: f64, burst_bytes: usize) -> Self {
        self.pacer = (mbps > 0.0).then(|| Mutex::new(Pacer::new(mbps, burst_bytes)));
        self
    }

    pub fn sealed(socket: UdpSocket, key: &SessionKey, session_id: u32, role: Role) -> Self {
        let (tx, rx) = match role {
            Role::Host => (Direction::HostToClient, Direction::ClientToHost),
            Role::Client => (Direction::ClientToHost, Direction::HostToClient),
        };
        Self {
            socket,
            sealed: Some(Sealed {
                sealer: Mutex::new((Sealer::new(key, session_id, tx), Vec::with_capacity(1500))),
                opener: Mutex::new(Opener::new(key, session_id, rx)),
            }),
            pacer: None,
        }
    }

    pub fn is_sealed(&self) -> bool {
        self.sealed.is_some()
    }

    pub fn socket(&self) -> &UdpSocket {
        &self.socket
    }

    /// Largest VIDEO fragment payload so the final datagram stays within
    /// `veylith_protocol::MAX_DATAGRAM`.
    pub fn max_fragment_payload(&self) -> usize {
        match self.sealed {
            Some(_) => veylith_protocol::MAX_FRAGMENT_PAYLOAD - media::OVERHEAD,
            None => veylith_protocol::MAX_FRAGMENT_PAYLOAD,
        }
    }

    /// Sends one v0 datagram (sealed first if this link is sealed).
    pub fn send_to(&self, datagram: &[u8], dest: SocketAddr) -> io::Result<()> {
        if let Some(p) = &self.pacer {
            let overhead = if self.sealed.is_some() { media::OVERHEAD } else { 0 };
            p.lock().unwrap().take(datagram.len() + overhead + 28); // + IPv4/UDP headers
        }
        match &self.sealed {
            None => self.socket.send_to(datagram, dest).map(|_| ()),
            Some(s) => {
                let mut g = s.sealer.lock().unwrap();
                let (sealer, buf) = &mut *g;
                sealer.seal_into(datagram, buf).map_err(io::Error::other)?;
                self.socket.send_to(buf, dest).map(|_| ())
            }
        }
    }

    /// Receives one datagram and returns the v0 datagram inside `buf`.
    /// `Ok(None)` = a datagram arrived but was rejected (counted in `stats`).
    /// Errors are socket errors, including the read timeout.
    pub fn recv<'a>(
        &self,
        buf: &'a mut [u8],
        stats: &mut RecvStats,
    ) -> io::Result<Option<(&'a [u8], SocketAddr)>> {
        let (n, from) = self.socket.recv_from(buf)?;
        match &self.sealed {
            None => Ok(Some((&buf[..n], from))),
            Some(s) => match s.opener.lock().unwrap().open_in_place(&mut buf[..n]) {
                Ok(plain) => Ok(Some((&*plain, from))),
                Err(e) => {
                    stats.rejected += 1;
                    tracing::debug!(%from, "rejected media datagram: {e}");
                    Ok(None)
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn pair() -> (MediaLink, MediaLink, SocketAddr, SocketAddr) {
        let key = SessionKey::generate().unwrap();
        let a = UdpSocket::bind("127.0.0.1:0").unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").unwrap();
        b.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        a.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let (aa, ba) = (a.local_addr().unwrap(), b.local_addr().unwrap());
        (MediaLink::sealed(a, &key, 7, Role::Host), MediaLink::sealed(b, &key, 7, Role::Client), aa, ba)
    }

    #[test]
    fn sealed_round_trip_and_reflection_rejected() {
        let (host, client, ha, ca) = pair();
        let mut buf = [0u8; 2048];
        let mut st = RecvStats::default();
        host.send_to(b"GS\0\x11hello", ca).unwrap();
        let (p, from) = client.recv(&mut buf, &mut st).unwrap().unwrap();
        assert_eq!(p, b"GS\0\x11hello");
        assert_eq!(from, ha);
        client.send_to(b"up", ha).unwrap();
        assert_eq!(host.recv(&mut buf, &mut st).unwrap().unwrap().0, b"up");
        // A host datagram reflected back to the host must not open.
        host.send_to(b"x", ha).unwrap();
        assert!(host.recv(&mut buf, &mut st).unwrap().is_none());
        // Plain datagrams are rejected by a sealed link.
        UdpSocket::bind("127.0.0.1:0").unwrap().send_to(b"GS\0\x01plain", ha).unwrap();
        assert!(host.recv(&mut buf, &mut st).unwrap().is_none());
        assert_eq!(st.rejected, 2);
        assert_eq!(host.max_fragment_payload() + 32 + veylith_protocol::VIDEO_HEADER_LEN, veylith_protocol::MAX_DATAGRAM);
    }

    #[test]
    fn pacer_limits_rate() {
        // 8 Mbit/s = 1 MB/s, 10 KB burst: 110 KB must take ≈ 100 ms.
        let mut p = Pacer::new(8.0, 10_000);
        let t = Instant::now();
        for _ in 0..110 {
            p.take(1000);
        }
        let ms = t.elapsed().as_millis();
        assert!((90..=140).contains(&ms), "took {ms} ms");
    }
}
