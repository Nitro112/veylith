//! PIN pairing (PROTOCOL.md v1 §2): Bluetooth-SSP-style passkey entry.
//!
//! Pure state machines, no I/O. A = client (TV), B = host. `fpA`/`fpB` are
//! the TLS certificate fingerprints *of the current connection* as each side
//! sees them, so a man-in-the-middle (who must present its own certificates
//! on both legs) produces different `fpA‖fpB` on the two legs and cannot
//! relay commitments.
//!
//! ## PIN encoding
//! The PIN is a uniform random integer `p` in `0..=999_999` (rejection
//! sampling from the OS RNG), shown as 6 zero-padded decimal digits. Because
//! `10^6 < 2^20` it fits in 20 bits. Round `i` (1-based, `i = 1..=20`) uses
//! bit `r_i = (p >> (i - 1)) & 1`, i.e. `r_1` is the least significant bit
//! and `r_20` the most significant.
//!
//! ## Commitment
//! `C = HMAC-SHA256(key = N, msg = fp_first(32) ‖ fp_second(32) ‖ bit)`
//! where `bit` is one byte `0x00` or `0x01` and `N` is 16 fresh random bytes
//! per round and side. The client commits with `(fpA, fpB)`, the host with
//! `(fpB, fpA)`. Verification is constant-time (`ring::hmac::verify`).
//!
//! ## Message sequence (this crate's concretisation of the spec)
//! 1. C→H `PAIR_REQUEST {id, name}`; H→C `PAIR_REQUEST {id, expires_in_s,
//!    rounds}` (PIN now shown on the host) or `PAIR_FAILED {id, reason}`.
//! 2. For i = 1..20: C→H `PAIR_COMMIT {i,c}`; H→C `PAIR_COMMIT {i,c}`;
//!    C→H `PAIR_REVEAL {i,n}` (host verifies); H→C `PAIR_REVEAL {i,n}`
//!    (client verifies).
//! 3. C→H `PAIR_OK {}` (client verified all 20 rounds); host stores the
//!    client and answers H→C `PAIR_OK {host_name}`; the client pins the host.
//! 4. Any mismatch / protocol violation / timeout: the detecting side sends
//!    `PAIR_FAILED {reason}` and both sides abandon the attempt.
//!
//! ## Security argument and limits
//! In each round each side commits before learning the other's bit, and the
//! host reveals its nonce only after verifying the client's. A MITM must
//! therefore commit to `r_i` on at least one leg before it can learn it,
//! i.e. it guesses one bit per round and is detected at its first wrong
//! guess, having learned at most the bits up to that round. The success
//! probability of one attempt is ≤ 10^-6 (one specific PIN out of 10^6; the
//! spec's "≤ 2^-20" is a slight overstatement since only 10^6 of the 2^20
//! values are valid PINs). Because a failed attempt leaks the bits of the
//! rounds completed so far, **a PIN is single-use**: [`PinManager`] discards
//! it after any attempt, successful or not.

use std::fmt;
use std::time::{Duration, Instant};

use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};

use crate::framing::{ControlMessage, PairCommit, PairFailed, PairOk, PairReveal};
use crate::identity::Fingerprint;

/// Number of commitment rounds (= PIN bits).
pub const ROUNDS: u8 = 20;
/// How long an issued PIN stays valid.
pub const PIN_LIFETIME: Duration = Duration::from_secs(120);
/// Consecutive failed attempts after which pairing locks until a local
/// operator unlocks it.
pub const MAX_FAILED_ATTEMPTS: u32 = 3;
pub const NONCE_LEN: usize = 16;

/// A 6-digit pairing PIN (value `0..=999_999`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Pin(u32);

impl Pin {
    pub const MAX: u32 = 999_999;

    /// Uniform random PIN from the OS RNG (rejection sampling on 20 bits).
    pub fn generate() -> Result<Self, ring::error::Unspecified> {
        let rng = SystemRandom::new();
        loop {
            let mut b = [0u8; 4];
            rng.fill(&mut b)?;
            let v = u32::from_be_bytes(b) & 0xF_FFFF;
            if v <= Self::MAX {
                return Ok(Self(v));
            }
        }
    }

    pub fn from_value(v: u32) -> Option<Self> {
        (v <= Self::MAX).then_some(Self(v))
    }

    /// Parses exactly 6 ASCII digits (what the user types on the TV).
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        if s.len() != 6 || !s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        s.parse().ok().and_then(Self::from_value)
    }

    pub fn value(self) -> u32 {
        self.0
    }

    /// Bit `r_i`, `i` in `1..=20`; `r_1` = least significant bit.
    pub fn bit(self, i: u8) -> bool {
        assert!((1..=ROUNDS).contains(&i), "round {i} out of range");
        (self.0 >> (i - 1)) & 1 == 1
    }
}

impl fmt::Display for Pin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:06}", self.0)
    }
}

impl fmt::Debug for Pin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Pin(******)")
    }
}

/// `HMAC-SHA256(key = nonce, first ‖ second ‖ bit)`.
pub fn commitment(
    nonce: &[u8; NONCE_LEN],
    first: &Fingerprint,
    second: &Fingerprint,
    bit: bool,
) -> [u8; 32] {
    let key = hmac::Key::new(hmac::HMAC_SHA256, nonce);
    let mut ctx = hmac::Context::with_key(&key);
    ctx.update(first.as_bytes());
    ctx.update(second.as_bytes());
    ctx.update(&[bit as u8]);
    let tag = ctx.sign();
    let mut out = [0u8; 32];
    out.copy_from_slice(tag.as_ref());
    out
}

/// Constant-time check of a revealed nonce against a commitment.
pub fn verify_commitment(
    commitment: &[u8; 32],
    nonce: &[u8; NONCE_LEN],
    first: &Fingerprint,
    second: &Fingerprint,
    bit: bool,
) -> bool {
    let key = hmac::Key::new(hmac::HMAC_SHA256, nonce);
    let mut msg = [0u8; 65];
    msg[..32].copy_from_slice(first.as_bytes());
    msg[32..64].copy_from_slice(second.as_bytes());
    msg[64] = bit as u8;
    hmac::verify(&key, &msg, commitment).is_ok()
}

fn nonce() -> Result<[u8; NONCE_LEN], PairError> {
    let mut n = [0u8; NONCE_LEN];
    SystemRandom::new().fill(&mut n).map_err(|_| PairError::Rng)?;
    Ok(n)
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PairError {
    #[error("commitment mismatch in round {round} (wrong PIN or man-in-the-middle)")]
    CommitmentMismatch { round: u8 },
    #[error("unexpected pairing message: {0}")]
    Protocol(String),
    #[error("PIN expired")]
    Expired,
    #[error("peer reported failure: {0}")]
    PeerFailed(String),
    #[error("pairing already failed")]
    AlreadyFailed,
    #[error("random number generator failure")]
    Rng,
}

impl PairError {
    /// `PAIR_FAILED` to send to the peer, unless the peer itself reported
    /// the failure.
    pub fn to_message(&self) -> Option<ControlMessage> {
        match self {
            Self::PeerFailed(_) => None,
            e => Some(ControlMessage::PairFailed(PairFailed {
                reason: e.to_string(),
            })),
        }
    }
}

/// Result of feeding one message into a pairing state machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Send this message to the peer and wait for the next one.
    Send(ControlMessage),
    /// Pairing succeeded. Host: store the client fingerprint, then send
    /// `PAIR_OK {host_name}`. Client: pin the host fingerprint.
    Done,
}

fn unexpected(m: &ControlMessage, state: &str) -> PairError {
    PairError::Protocol(format!("{} while {state}", m.type_name()))
}

// ------------------------------------------------------------------ client

#[derive(Debug)]
enum ClientState {
    Start,
    AwaitCommit { i: u8, nonce: [u8; NONCE_LEN] },
    AwaitReveal { i: u8, peer_c: [u8; 32] },
    AwaitHostOk,
    Done,
    Failed,
}

impl ClientState {
    fn name(&self) -> &'static str {
        match self {
            Self::Start => "not started",
            Self::AwaitCommit { .. } => "awaiting host commitment",
            Self::AwaitReveal { .. } => "awaiting host reveal",
            Self::AwaitHostOk => "awaiting host PAIR_OK",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }
}

/// Client (TV, role A) side of passkey entry.
#[derive(Debug)]
pub struct ClientPairing {
    own: Fingerprint,
    host: Fingerprint,
    pin: Pin,
    state: ClientState,
}

impl ClientPairing {
    /// `own` = this client's certificate fingerprint, `host` = fingerprint of
    /// the certificate the host presented on this TLS connection, `pin` =
    /// what the user typed.
    pub fn new(own: Fingerprint, host: Fingerprint, pin: Pin) -> Self {
        Self {
            own,
            host,
            pin,
            state: ClientState::Start,
        }
    }

    pub fn host_fingerprint(&self) -> Fingerprint {
        self.host
    }

    pub fn is_done(&self) -> bool {
        matches!(self.state, ClientState::Done)
    }

    /// First `PAIR_COMMIT` (round 1). Call after the host accepted
    /// `PAIR_REQUEST` and the user entered the PIN.
    pub fn start(&mut self) -> Result<ControlMessage, PairError> {
        if !matches!(self.state, ClientState::Start) {
            self.state = ClientState::Failed;
            return Err(PairError::Protocol("start called twice".into()));
        }
        self.commit_round(1)
    }

    fn commit_round(&mut self, i: u8) -> Result<ControlMessage, PairError> {
        let n = nonce()?;
        let c = commitment(&n, &self.own, &self.host, self.pin.bit(i));
        self.state = ClientState::AwaitCommit { i, nonce: n };
        Ok(ControlMessage::PairCommit(PairCommit { i, c }))
    }

    /// Feeds one message from the host.
    pub fn handle(&mut self, msg: &ControlMessage) -> Result<Step, PairError> {
        let r = self.step(msg);
        if r.is_err() {
            self.state = ClientState::Failed;
        }
        r
    }

    fn step(&mut self, msg: &ControlMessage) -> Result<Step, PairError> {
        if let ControlMessage::PairFailed(f) = msg {
            return Err(PairError::PeerFailed(f.reason.clone()));
        }
        match (&self.state, msg) {
            (ClientState::Failed, _) => Err(PairError::AlreadyFailed),
            (ClientState::AwaitCommit { i, nonce }, ControlMessage::PairCommit(pc)) if pc.i == *i => {
                let (i, n) = (*i, *nonce);
                self.state = ClientState::AwaitReveal { i, peer_c: pc.c };
                Ok(Step::Send(ControlMessage::PairReveal(PairReveal { i, n })))
            }
            (ClientState::AwaitReveal { i, peer_c }, ControlMessage::PairReveal(pr)) if pr.i == *i => {
                let i = *i;
                if !verify_commitment(peer_c, &pr.n, &self.host, &self.own, self.pin.bit(i)) {
                    return Err(PairError::CommitmentMismatch { round: i });
                }
                if i < ROUNDS {
                    Ok(Step::Send(self.commit_round(i + 1)?))
                } else {
                    self.state = ClientState::AwaitHostOk;
                    Ok(Step::Send(ControlMessage::PairOk(PairOk::default())))
                }
            }
            (ClientState::AwaitHostOk, ControlMessage::PairOk(_)) => {
                self.state = ClientState::Done;
                Ok(Step::Done)
            }
            (s, m) => Err(unexpected(m, s.name())),
        }
    }
}

// ------------------------------------------------------------------ host

#[derive(Debug)]
enum HostState {
    AwaitCommit { i: u8 },
    AwaitReveal { i: u8, peer_c: [u8; 32], nonce: [u8; NONCE_LEN] },
    AwaitConfirm,
    Done,
    Failed,
}

impl HostState {
    fn name(&self) -> &'static str {
        match self {
            Self::AwaitCommit { .. } => "awaiting client commitment",
            Self::AwaitReveal { .. } => "awaiting client reveal",
            Self::AwaitConfirm => "awaiting client PAIR_OK",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }
}

/// Host (role B) side of passkey entry for one connection and one PIN.
#[derive(Debug)]
pub struct HostPairing {
    own: Fingerprint,
    client: Fingerprint,
    pin: Pin,
    expires_at: Instant,
    state: HostState,
}

impl HostPairing {
    /// `own` = host certificate fingerprint, `client` = fingerprint of the
    /// certificate the client presented on this TLS connection, `pin` and
    /// `expires_at` from [`PinManager::issue`].
    pub fn new(own: Fingerprint, client: Fingerprint, pin: Pin, expires_at: Instant) -> Self {
        Self {
            own,
            client,
            pin,
            expires_at,
            state: HostState::AwaitCommit { i: 1 },
        }
    }

    pub fn client_fingerprint(&self) -> Fingerprint {
        self.client
    }

    pub fn is_done(&self) -> bool {
        matches!(self.state, HostState::Done)
    }

    /// Feeds one message from the client at time `now`.
    pub fn handle(&mut self, msg: &ControlMessage, now: Instant) -> Result<Step, PairError> {
        let r = self.step(msg, now);
        if r.is_err() {
            self.state = HostState::Failed;
        }
        r
    }

    fn step(&mut self, msg: &ControlMessage, now: Instant) -> Result<Step, PairError> {
        if matches!(self.state, HostState::Failed) {
            return Err(PairError::AlreadyFailed);
        }
        if let ControlMessage::PairFailed(f) = msg {
            return Err(PairError::PeerFailed(f.reason.clone()));
        }
        if now >= self.expires_at {
            return Err(PairError::Expired);
        }
        match (&self.state, msg) {
            (HostState::AwaitCommit { i }, ControlMessage::PairCommit(pc)) if pc.i == *i => {
                let i = *i;
                let n = nonce()?;
                let c = commitment(&n, &self.own, &self.client, self.pin.bit(i));
                self.state = HostState::AwaitReveal {
                    i,
                    peer_c: pc.c,
                    nonce: n,
                };
                Ok(Step::Send(ControlMessage::PairCommit(PairCommit { i, c })))
            }
            (HostState::AwaitReveal { i, peer_c, nonce }, ControlMessage::PairReveal(pr))
                if pr.i == *i =>
            {
                let (i, n) = (*i, *nonce);
                if !verify_commitment(peer_c, &pr.n, &self.client, &self.own, self.pin.bit(i)) {
                    return Err(PairError::CommitmentMismatch { round: i });
                }
                self.state = if i < ROUNDS {
                    HostState::AwaitCommit { i: i + 1 }
                } else {
                    HostState::AwaitConfirm
                };
                Ok(Step::Send(ControlMessage::PairReveal(PairReveal { i, n })))
            }
            (HostState::AwaitConfirm, ControlMessage::PairOk(_)) => {
                self.state = HostState::Done;
                Ok(Step::Done)
            }
            (s, m) => Err(unexpected(m, s.name())),
        }
    }
}

// ------------------------------------------------------------------ PINs

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PinError {
    #[error("pairing is locked after too many failed attempts; unlock it on the host")]
    Locked,
    #[error("another pairing attempt is in progress")]
    Busy,
    #[error("random number generator failure")]
    Rng,
}

/// A PIN handed out for one pairing attempt.
#[derive(Debug, Clone, Copy)]
pub struct IssuedPin {
    pub pin: Pin,
    pub expires_at: Instant,
}

/// Host-side PIN policy.
///
/// * `issue` (on `PAIR_REQUEST`) creates a fresh PIN valid for 120 s and
///   dedicates it to that one attempt; while it is live other requests get
///   [`PinError::Busy`].
/// * `finish` must be called when the attempt ends. The PIN is discarded
///   either way (single-use, see module docs). Failures are counted; after
///   3 consecutive failures `issue` returns [`PinError::Locked`] until the
///   local operator calls `unlock`. An attempt whose PIN expired without
///   `finish` counts as failed.
///
/// This is how "3 attempts, then a new PIN" from the spec is realised
/// without ever reusing a PIN that a failed attempt partially disclosed.
#[derive(Debug)]
pub struct PinManager {
    lifetime: Duration,
    max_failures: u32,
    failures: u32,
    active: Option<IssuedPin>,
}

impl Default for PinManager {
    fn default() -> Self {
        Self::new()
    }
}

impl PinManager {
    pub fn new() -> Self {
        Self::with_limits(PIN_LIFETIME, MAX_FAILED_ATTEMPTS)
    }

    pub fn with_limits(lifetime: Duration, max_failures: u32) -> Self {
        Self {
            lifetime,
            max_failures,
            failures: 0,
            active: None,
        }
    }

    pub fn is_locked(&self) -> bool {
        self.failures >= self.max_failures
    }

    pub fn failures(&self) -> u32 {
        self.failures
    }

    /// Issues a PIN for a new attempt (to be shown in the host UI).
    pub fn issue(&mut self, now: Instant) -> Result<IssuedPin, PinError> {
        if let Some(a) = self.active {
            if now < a.expires_at {
                return Err(PinError::Busy);
            }
            // Abandoned attempt: counts as a failure.
            self.active = None;
            self.failures += 1;
        }
        if self.is_locked() {
            return Err(PinError::Locked);
        }
        let pin = Pin::generate().map_err(|_| PinError::Rng)?;
        let issued = IssuedPin {
            pin,
            expires_at: now + self.lifetime,
        };
        self.active = Some(issued);
        Ok(issued)
    }

    /// Ends the current attempt; the PIN is discarded.
    pub fn finish(&mut self, success: bool) {
        if self.active.take().is_none() {
            return;
        }
        if success {
            self.failures = 0;
        } else {
            self.failures += 1;
        }
    }

    /// Local operator action: clear the failure counter and any live PIN.
    pub fn unlock(&mut self) {
        self.failures = 0;
        self.active = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framing::ControlMessage as M;

    fn fp() -> Fingerprint {
        let mut b = [0u8; 32];
        SystemRandom::new().fill(&mut b).unwrap();
        Fingerprint(b)
    }

    fn far() -> Instant {
        Instant::now() + Duration::from_secs(3600)
    }

    fn send(s: Step) -> ControlMessage {
        match s {
            Step::Send(m) => m,
            Step::Done => panic!("unexpected Done"),
        }
    }

    #[allow(dead_code)] // error payloads are kept for debugging output
    #[derive(Debug)]
    enum Outcome {
        Paired,
        ClientFailed(PairError),
        HostFailed(PairError),
    }

    /// Runs both honest machines against each other in memory.
    fn run(client: &mut ClientPairing, host: &mut HostPairing) -> Outcome {
        let mut to_host = client.start().unwrap();
        loop {
            let reply = match host.handle(&to_host, Instant::now()) {
                Ok(Step::Done) => {
                    // host stores client, replies PAIR_OK
                    return match client.handle(&M::PairOk(PairOk { host_name: Some("h".into()) })) {
                        Ok(Step::Done) => Outcome::Paired,
                        Ok(s) => panic!("{s:?}"),
                        Err(e) => Outcome::ClientFailed(e),
                    };
                }
                Ok(Step::Send(m)) => m,
                Err(e) => {
                    if let Some(m) = e.to_message() {
                        let _ = client.handle(&m);
                    }
                    return Outcome::HostFailed(e);
                }
            };
            to_host = match client.handle(&reply) {
                Ok(Step::Send(m)) => m,
                Ok(Step::Done) => panic!("client done before host"),
                Err(e) => {
                    if let Some(m) = e.to_message() {
                        let _ = host.handle(&m, Instant::now());
                    }
                    return Outcome::ClientFailed(e);
                }
            };
        }
    }

    #[test]
    fn pin_generation_range_format_and_bits() {
        for _ in 0..2000 {
            let p = Pin::generate().unwrap();
            assert!(p.value() <= Pin::MAX);
            let s = p.to_string();
            assert_eq!(s.len(), 6);
            assert_eq!(Pin::parse(&s), Some(p));
        }
        assert_eq!(Pin::from_value(7).unwrap().to_string(), "000007");
        assert!(Pin::parse("12345").is_none());
        assert!(Pin::parse("1234567").is_none());
        assert!(Pin::parse("12a456").is_none());
        assert!(Pin::parse("+12345").is_none());
        assert!(Pin::from_value(1_000_000).is_none());
        let p = Pin::from_value(0b1000_0000_0000_0000_0101).unwrap(); // 524293
        assert!(p.bit(1));
        assert!(!p.bit(2));
        assert!(p.bit(3));
        assert!(p.bit(20));
        assert!(!p.bit(19));
        assert_eq!(format!("{p:?}"), "Pin(******)");
    }

    #[test]
    fn pin_distribution_covers_high_and_low_values() {
        // Sanity check that rejection sampling doesn't truncate the range.
        let (mut lo, mut hi) = (false, false);
        for _ in 0..5000 {
            let v = Pin::generate().unwrap().value();
            lo |= v < 100_000;
            hi |= v >= 900_000;
        }
        assert!(lo && hi);
    }

    #[test]
    fn correct_pin_pairs_both_sides() {
        let (a, b) = (fp(), fp());
        let pin = Pin::generate().unwrap();
        let mut c = ClientPairing::new(a, b, pin);
        let mut h = HostPairing::new(b, a, pin, far());
        assert!(matches!(run(&mut c, &mut h), Outcome::Paired));
        assert!(c.is_done() && h.is_done());
        assert_eq!(c.host_fingerprint(), b);
        assert_eq!(h.client_fingerprint(), a);
    }

    #[test]
    fn wrong_pin_fails_at_first_differing_bit() {
        let (a, b) = (fp(), fp());
        for k in 1..=ROUNDS {
            let real = Pin::from_value(0).unwrap();
            let typed = Pin::from_value(1 << (k - 1)).unwrap(); // differs only in r_k
            let mut c = ClientPairing::new(a, b, typed);
            let mut h = HostPairing::new(b, a, real, far());
            match run(&mut c, &mut h) {
                // The client reveals first, so the host detects it.
                Outcome::HostFailed(PairError::CommitmentMismatch { round }) => assert_eq!(round, k),
                _ => panic!("round {k}: expected host-detected mismatch"),
            }
            assert!(!c.is_done() && !h.is_done());
            // Both machines are now dead.
            assert_eq!(
                h.handle(&M::PairOk(PairOk::default()), Instant::now()),
                Err(PairError::AlreadyFailed)
            );
        }
    }

    #[test]
    fn mismatched_fingerprints_fail_round_one() {
        // Same PIN, but the two sides disagree on fingerprints (what a relaying
        // MITM produces): detected in round 1.
        let pin = Pin::generate().unwrap();
        let (a, b, m) = (fp(), fp(), fp());
        let mut c = ClientPairing::new(a, m, pin);
        let mut h = HostPairing::new(b, a, pin, far());
        assert!(matches!(
            run(&mut c, &mut h),
            Outcome::HostFailed(PairError::CommitmentMismatch { round: 1 })
        ));
    }

    #[test]
    fn tampered_client_commitment_detected_by_host() {
        let (a, b) = (fp(), fp());
        let pin = Pin::generate().unwrap();
        let mut c = ClientPairing::new(a, b, pin);
        let mut h = HostPairing::new(b, a, pin, far());
        let mut m = c.start().unwrap();
        if let M::PairCommit(pc) = &mut m {
            pc.c[0] ^= 1;
        }
        let hc = send(h.handle(&m, Instant::now()).unwrap());
        let reveal = send(c.handle(&hc).unwrap());
        assert_eq!(
            h.handle(&reveal, Instant::now()),
            Err(PairError::CommitmentMismatch { round: 1 })
        );
    }

    #[test]
    fn tampered_host_commitment_detected_by_client() {
        let (a, b) = (fp(), fp());
        let pin = Pin::generate().unwrap();
        let mut c = ClientPairing::new(a, b, pin);
        let mut h = HostPairing::new(b, a, pin, far());
        let m = c.start().unwrap();
        let mut hc = send(h.handle(&m, Instant::now()).unwrap());
        if let M::PairCommit(pc) = &mut hc {
            pc.c[31] ^= 0x80;
        }
        let reveal = send(c.handle(&hc).unwrap());
        let hr = send(h.handle(&reveal, Instant::now()).unwrap());
        assert_eq!(c.handle(&hr), Err(PairError::CommitmentMismatch { round: 1 }));
        let failed = PairError::CommitmentMismatch { round: 1 }.to_message().unwrap();
        assert!(matches!(h.handle(&failed, Instant::now()), Err(PairError::PeerFailed(_))));
    }

    #[test]
    fn tampered_reveals_detected() {
        let (a, b) = (fp(), fp());
        let pin = Pin::generate().unwrap();
        // Client reveal tampered → host detects.
        let mut c = ClientPairing::new(a, b, pin);
        let mut h = HostPairing::new(b, a, pin, far());
        let hc = send(h.handle(&c.start().unwrap(), Instant::now()).unwrap());
        let mut r = send(c.handle(&hc).unwrap());
        if let M::PairReveal(pr) = &mut r {
            pr.n[5] ^= 4;
        }
        assert!(matches!(h.handle(&r, Instant::now()), Err(PairError::CommitmentMismatch { .. })));
        // Host reveal tampered → client detects.
        let mut c = ClientPairing::new(a, b, pin);
        let mut h = HostPairing::new(b, a, pin, far());
        let hc = send(h.handle(&c.start().unwrap(), Instant::now()).unwrap());
        let r = send(c.handle(&hc).unwrap());
        let mut hr = send(h.handle(&r, Instant::now()).unwrap());
        if let M::PairReveal(pr) = &mut hr {
            pr.n[0] ^= 1;
        }
        assert!(matches!(c.handle(&hr), Err(PairError::CommitmentMismatch { .. })));
    }

    #[test]
    fn protocol_violations_fail() {
        let (a, b) = (fp(), fp());
        let pin = Pin::generate().unwrap();
        // Reveal before commit.
        let mut h = HostPairing::new(b, a, pin, far());
        let r = M::PairReveal(PairReveal { i: 1, n: [0; 16] });
        assert!(matches!(h.handle(&r, Instant::now()), Err(PairError::Protocol(_))));
        // Wrong round index.
        let mut h = HostPairing::new(b, a, pin, far());
        let cm = M::PairCommit(PairCommit { i: 2, c: [0; 32] });
        assert!(matches!(h.handle(&cm, Instant::now()), Err(PairError::Protocol(_))));
        // Premature PAIR_OK (skipping rounds).
        let mut h = HostPairing::new(b, a, pin, far());
        assert!(matches!(
            h.handle(&M::PairOk(PairOk::default()), Instant::now()),
            Err(PairError::Protocol(_))
        ));
        let mut c = ClientPairing::new(a, b, pin);
        c.start().unwrap();
        assert!(matches!(c.handle(&M::PairOk(PairOk::default())), Err(PairError::Protocol(_))));
        // Non-pairing message.
        let mut c = ClientPairing::new(a, b, pin);
        c.start().unwrap();
        assert!(matches!(c.handle(&M::Stop), Err(PairError::Protocol(_))));
    }

    #[test]
    fn expired_pin_is_refused() {
        let (a, b) = (fp(), fp());
        let pin = Pin::generate().unwrap();
        let t0 = Instant::now();
        let mut c = ClientPairing::new(a, b, pin);
        let mut h = HostPairing::new(b, a, pin, t0 + PIN_LIFETIME);
        let m = c.start().unwrap();
        assert_eq!(h.handle(&m, t0 + PIN_LIFETIME), Err(PairError::Expired));
    }

    // ------------------------------------------------------------ MITM

    /// Which leg the MITM gambles on in a round.
    #[derive(Clone, Copy)]
    enum Leg {
        /// Commit to the client before learning r_i from the client's reveal.
        Client,
        /// Commit to the host before learning r_i from the host's reveal.
        Host,
    }

    #[derive(Debug, PartialEq, Eq)]
    enum MitmResult {
        /// Both honest parties paired with the attacker's certificates.
        Completed,
        DetectedByClient { round: u8 },
        DetectedByHost { round: u8 },
    }

    /// Learns the committed bit from an opened commitment (2 candidates).
    fn learn(c: &[u8; 32], n: &[u8; 16], first: &Fingerprint, second: &Fingerprint) -> bool {
        if verify_commitment(c, n, first, second, true) {
            true
        } else {
            assert!(verify_commitment(c, n, first, second, false));
            false
        }
    }

    /// Adaptive active MITM between an honest client (A) and honest host (B).
    /// The client sees the MITM's certificate `m1` as "host", the host sees
    /// `m2` as "client". `guess(i)` is the MITM's guess for r_i on the leg it
    /// gambles on; `leg(i)` picks the leg. On the other leg it always uses
    /// the bit it has just learned.
    fn mitm_attack(
        pin: Pin,
        guess: impl Fn(u8) -> bool,
        leg: impl Fn(u8) -> Leg,
    ) -> (MitmResult, u8) {
        let (a, b, m1, m2) = (fp(), fp(), fp(), fp());
        let mut client = ClientPairing::new(a, m1, pin);
        let mut host = HostPairing::new(b, m2, pin, far());
        let now = Instant::now;
        let mut client_msg = client.start().unwrap();
        let mut learned = 0u8;
        for i in 1..=ROUNDS {
            let M::PairCommit(ca) = client_msg.clone() else { panic!() };
            assert_eq!(ca.i, i);
            match leg(i) {
                Leg::Client => {
                    let nm = nonce().unwrap();
                    let g = guess(i);
                    let cm = M::PairCommit(PairCommit { i, c: commitment(&nm, &m1, &a, g) });
                    let M::PairReveal(ra) = send(client.handle(&cm).unwrap()) else { panic!() };
                    let ri = learn(&ca.c, &ra.n, &a, &m1);
                    learned += 1;
                    match client.handle(&M::PairReveal(PairReveal { i, n: nm })) {
                        Ok(s) => client_msg = send(s),
                        Err(_) => return (MitmResult::DetectedByClient { round: i }, learned),
                    }
                    // Host leg with the learned bit always passes.
                    let nm2 = nonce().unwrap();
                    let cm2 = M::PairCommit(PairCommit { i, c: commitment(&nm2, &m2, &b, ri) });
                    send(host.handle(&cm2, now()).unwrap());
                    send(host.handle(&M::PairReveal(PairReveal { i, n: nm2 }), now()).unwrap());
                }
                Leg::Host => {
                    let nm2 = nonce().unwrap();
                    let g = guess(i);
                    let cm2 = M::PairCommit(PairCommit { i, c: commitment(&nm2, &m2, &b, g) });
                    let M::PairCommit(cb) = send(host.handle(&cm2, now()).unwrap()) else { panic!() };
                    let rb = match host.handle(&M::PairReveal(PairReveal { i, n: nm2 }), now()) {
                        Ok(s) => send(s),
                        Err(_) => return (MitmResult::DetectedByHost { round: i }, learned),
                    };
                    let M::PairReveal(rb) = rb else { panic!() };
                    let ri = learn(&cb.c, &rb.n, &b, &m2);
                    learned += 1;
                    // Client leg with the learned bit always passes.
                    let nm = nonce().unwrap();
                    let cm = M::PairCommit(PairCommit { i, c: commitment(&nm, &m1, &a, ri) });
                    send(client.handle(&cm).unwrap());
                    client_msg = send(client.handle(&M::PairReveal(PairReveal { i, n: nm })).unwrap());
                }
            }
        }
        // client_msg is the client's PAIR_OK.
        assert!(matches!(client_msg, M::PairOk(_)));
        assert_eq!(host.handle(&client_msg, now()), Ok(Step::Done));
        assert_eq!(client.handle(&M::PairOk(PairOk::default())), Ok(Step::Done));
        // Both sides would now pin the attacker.
        assert_eq!(host.client_fingerprint(), m2);
        assert_eq!(client.host_fingerprint(), m1);
        (MitmResult::Completed, learned)
    }

    #[test]
    fn mitm_relaying_unchanged_is_detected_in_round_one() {
        // Pure relay: the MITM forwards the client's commitments/reveals to the
        // host and vice versa. Fingerprints differ per leg, so it fails.
        let pin = Pin::generate().unwrap();
        let (a, b, m1, m2) = (fp(), fp(), fp(), fp());
        let mut client = ClientPairing::new(a, m1, pin);
        let mut host = HostPairing::new(b, m2, pin, far());
        let c1 = client.start().unwrap();
        let h1 = send(host.handle(&c1, Instant::now()).unwrap());
        let c2 = send(client.handle(&h1).unwrap());
        assert_eq!(
            host.handle(&c2, Instant::now()),
            Err(PairError::CommitmentMismatch { round: 1 })
        );
    }

    #[test]
    fn mitm_is_detected_at_first_wrong_guess_on_either_leg() {
        // The MITM gets the first k bits right (as if by luck) and then
        // guesses wrong: it is detected in round k+1 by the party it gambled
        // against, having learned at most k+1 bits; it never completes.
        for &leg in &[Leg::Client, Leg::Host] {
            for k in 0..ROUNDS {
                let pin = Pin::generate().unwrap();
                let guess = |i: u8| if i <= k { pin.bit(i) } else { !pin.bit(i) };
                let (res, learned) = mitm_attack(pin, guess, |_| leg);
                let expected = match leg {
                    Leg::Client => MitmResult::DetectedByClient { round: k + 1 },
                    Leg::Host => MitmResult::DetectedByHost { round: k + 1 },
                };
                assert_eq!(res, expected);
                assert!(learned <= k + 1);
            }
        }
    }

    #[test]
    fn mitm_with_random_guesses_completes_only_if_every_guess_is_right() {
        use std::cell::RefCell;
        let mut rounds_survived = 0u32;
        let trials = 2000;
        for t in 0..trials {
            let pin = Pin::generate().unwrap();
            let mut g = [0u8; 20];
            SystemRandom::new().fill(&mut g).unwrap();
            let guesses: [bool; 20] = std::array::from_fn(|i| g[i] & 1 == 1);
            let legs: [Leg; 20] =
                std::array::from_fn(|i| if (g[i] >> 1) & 1 == 1 { Leg::Client } else { Leg::Host });
            let all_right = (1..=ROUNDS).all(|i| guesses[i as usize - 1] == pin.bit(i));
            let used = RefCell::new(0);
            let (res, _) = mitm_attack(
                pin,
                |i| {
                    *used.borrow_mut() += 1;
                    guesses[i as usize - 1]
                },
                |i| legs[i as usize - 1],
            );
            let first_wrong = (1..=ROUNDS).find(|&i| guesses[i as usize - 1] != pin.bit(i));
            match res {
                MitmResult::Completed => assert!(all_right, "trial {t}"),
                MitmResult::DetectedByClient { round } | MitmResult::DetectedByHost { round } => {
                    assert_eq!(Some(round), first_wrong);
                    rounds_survived += u32::from(round - 1);
                }
            }
            assert_eq!(*used.borrow(), first_wrong.unwrap_or(ROUNDS) as i32);
        }
        // Geometric(1/2): mean number of rounds survived ≈ 1.
        let mean = rounds_survived as f64 / trials as f64;
        assert!((0.75..1.25).contains(&mean), "mean rounds survived {mean}");
    }

    #[test]
    fn mitm_knowing_the_pin_succeeds_control() {
        // Control experiment: with the PIN the attack works, i.e. the PIN
        // bits are exactly what the MITM lacks.
        let pin = Pin::generate().unwrap();
        let (res, _) = mitm_attack(pin, |i| pin.bit(i), |i| if i % 2 == 0 { Leg::Host } else { Leg::Client });
        assert_eq!(res, MitmResult::Completed);
    }

    #[test]
    fn attacker_without_honest_client_must_guess_all_bits() {
        // A rogue client that doesn't know the PIN, talking directly to the
        // host: it fails at the first bit where its guess differs.
        let (a, b) = (fp(), fp());
        let real = Pin::generate().unwrap();
        let guess = Pin::from_value((real.value() + 1) % (Pin::MAX + 1)).unwrap();
        let first_diff = (1..=ROUNDS).find(|&i| real.bit(i) != guess.bit(i)).unwrap();
        let mut c = ClientPairing::new(a, b, guess);
        let mut h = HostPairing::new(b, a, real, far());
        match run(&mut c, &mut h) {
            Outcome::HostFailed(PairError::CommitmentMismatch { round }) => assert_eq!(round, first_diff),
            _ => panic!("expected failure"),
        }
    }

    // ------------------------------------------------------------ PinManager

    #[test]
    fn pin_manager_busy_expiry_lockout_unlock() {
        let t0 = Instant::now();
        let mut pm = PinManager::new();
        let p1 = pm.issue(t0).unwrap();
        assert_eq!(p1.expires_at, t0 + PIN_LIFETIME);
        assert_eq!(pm.issue(t0 + Duration::from_secs(1)).unwrap_err(), PinError::Busy);
        pm.finish(false);
        assert_eq!(pm.failures(), 1);
        // Fresh PIN after a failure (the old one is never reused).
        pm.issue(t0).unwrap();
        pm.finish(false);
        assert_eq!(pm.failures(), 2);
        // An abandoned attempt (expired without finish) counts as failure.
        pm.issue(t0).unwrap();
        assert_eq!(pm.issue(t0 + PIN_LIFETIME).unwrap_err(), PinError::Locked);
        assert!(pm.is_locked());
        assert_eq!(pm.issue(t0 + PIN_LIFETIME * 10).unwrap_err(), PinError::Locked);
        pm.unlock();
        pm.issue(t0).unwrap();
        pm.finish(true);
        assert_eq!(pm.failures(), 0);
        // finish without an active attempt is a no-op.
        pm.finish(false);
        assert_eq!(pm.failures(), 0);
    }

    #[test]
    fn success_resets_failure_count() {
        let t0 = Instant::now();
        let mut pm = PinManager::new();
        for _ in 0..2 {
            pm.issue(t0).unwrap();
            pm.finish(false);
        }
        pm.issue(t0).unwrap();
        pm.finish(true);
        assert_eq!(pm.failures(), 0);
        assert!(!pm.is_locked());
    }
}
