//! Prints known-answer vectors for client implementations in other languages
//! (the Android client's JVM tests, `client/android-tv/app/src/test/.../
//! SecureVectorsTest.kt`, embed this output). Deterministic: fixed keys,
//! nonces, fingerprints and PINs.
//!
//! ```text
//! cargo run -p veylith-session-security --example kat_vectors
//! ```

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use veylith_session_security::Fingerprint;
use veylith_session_security::framing::{
    ControlMessage as M, Envelope, PairCommit, PairReveal, Session, SessionState,
};
use veylith_session_security::media::{Direction, Opener, Sealer, SessionKey};
use veylith_session_security::pairing::{Pin, commitment};

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn seq_bytes(start: u8) -> [u8; 32] {
    std::array::from_fn(|i| start.wrapping_add(i as u8))
}

fn main() {
    // --- pairing commitments
    let fp_a = Fingerprint(seq_bytes(0xA0)); // client
    let fp_b = Fingerprint(seq_bytes(0x10)); // host
    let nonce: [u8; 16] = std::array::from_fn(|i| i as u8);
    println!("fpA = {}", fp_a.to_hex());
    println!("fpB = {}", fp_b.to_hex());
    println!("nonce = {}", hex(&nonce));
    for bit in [false, true] {
        let c = commitment(&nonce, &fp_a, &fp_b, bit);
        println!("commit(nonce, fpA, fpB, {}) = {} b64={}", bit as u8, hex(&c), STANDARD.encode(c));
        let c = commitment(&nonce, &fp_b, &fp_a, bit);
        println!("commit(nonce, fpB, fpA, {}) = {} b64={}", bit as u8, hex(&c), STANDARD.encode(c));
    }

    // --- PIN bit order
    for v in [123_456u32, 999_999, 1] {
        let p = Pin::from_value(v).unwrap();
        let bits: String = (1..=20).map(|i| if p.bit(i) { '1' } else { '0' }).collect();
        println!("pin {p} bits r1..r20 = {bits}");
    }

    // --- control frames as the host encodes them
    let frames = [
        Envelope::new(Some(7), M::PairCommit(PairCommit { i: 3, c: commitment(&nonce, &fp_b, &fp_a, true) })),
        Envelope::new(None, M::PairReveal(PairReveal { i: 20, n: nonce })),
        Envelope::new(
            Some(9),
            M::Session(Session {
                state: SessionState::PreparingDisplay,
                session_id: Some(0x1234_5678),
                media_port: Some(48100),
                key_b64: Some(SessionKey::from_bytes(std::array::from_fn(|i| i as u8)).to_b64()),
                codec: Some("hevc".into()),
                width: Some(1920),
                height: Some(1080),
                fps: Some(60),
                error: None,
                monitors: None,
                monitor: None,
            }),
        ),
    ];
    for f in &frames {
        let json = f.encode().unwrap();
        println!("frame json = {}", String::from_utf8(json).unwrap());
    }

    // --- sealed media
    let key = SessionKey::from_bytes(std::array::from_fn(|i| i as u8));
    let sid = 0x1234_5678;
    println!("key = 000102030405060708090a0b0c0d0e0f session_id = 0x{sid:08x}");
    // v0 HELLO 1920x1080@60 codecs=3
    let hello = [0x47, 0x53, 0x00, 0x01, 0x07, 0x80, 0x04, 0x38, 60, 3];
    let mut c2h = Sealer::new(&key, sid, Direction::ClientToHost);
    println!("plain = {}", hex(&hello));
    for seq in 1..=2 {
        println!("sealed C2H seq {seq} = {}", hex(&c2h.seal(&hello).unwrap()));
    }
    let mut h2c = Sealer::new(&key, sid, Direction::HostToClient);
    let pong = [0x47, 0x53, 0x00, 0x12, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 2];
    println!("plain pong = {}", hex(&pong));
    let d = h2c.seal(&pong).unwrap();
    println!("sealed H2C seq 1 = {}", hex(&d));
    // Self-check.
    let mut o = Opener::new(&key, sid, Direction::HostToClient);
    assert_eq!(o.open(&d).unwrap(), pong);
}
