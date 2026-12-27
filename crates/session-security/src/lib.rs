//! Production session security for Veylith (PROTOCOL.md "Production
//! session protocol v1", SECURITY.md).
//!
//! Library only, synchronous, no I/O except files ([`identity`],
//! [`devices`]) and blocking `std::net` TLS wrappers ([`tls`]).
//!
//! | module | spec | provides |
//! |---|---|---|
//! | [`identity`] | §1 | ECDSA P-256 key + self-signed cert, load-or-create, SHA-256 [`Fingerprint`] |
//! | [`tls`] | §1 | rustls (ring provider) TLS 1.3 mutual-auth configs, accept/connect, [`tls::peer_fingerprint`] |
//! | [`framing`] | §1, §3 | `u32 BE length + JSON` frames ≤ 1 MiB, typed [`framing::ControlMessage`] |
//! | [`pairing`] | §2 | PIN, 20-round passkey-entry state machines, [`pairing::PinManager`] |
//! | [`devices`] | §2 | `paired.json` store (add/remove/contains) |
//! | [`media`] | §4 | AES-128-GCM [`media::Sealer`]/[`media::Opener`] with 1024-entry replay window |
//!
//! # Threat model
//! Attacker on the same LAN who can observe, inject, drop, replay and
//! modify traffic, and run its own host or client software (active MITM).
//!
//! **Covered (given correct integration):**
//! * Confidentiality and integrity of control traffic (TLS 1.3, mutual
//!   authentication: each peer proves possession of the private key of the
//!   certificate it presents).
//! * Authorisation by pinned fingerprint: the host serves only paired client
//!   fingerprints (except pairing messages); the client talks only to the
//!   pinned host fingerprint.
//! * MITM during pairing: the 6-digit PIN, shown on the host and typed on
//!   the TV, is committed bit-by-bit and bound to both connection
//!   fingerprints; a MITM succeeds with probability ≤ 10⁻⁶ per attempt, a
//!   PIN is single-use, and 3 consecutive failures lock pairing until a local
//!   unlock.
//! * Confidentiality, integrity, session binding, direction binding and
//!   replay protection of media/input datagrams (AES-128-GCM, per-session
//!   random key delivered over TLS, counter nonces, sliding window).
//! * Malformed input: frame size limit before allocation, typed decoding,
//!   unknown/unexpected types become errors, never panics.
//!
//! **Not covered:**
//! * A local attacker with the user's Windows account (can read `key.pem`,
//!   `paired.json`); keys rely on the per-user ACL of `%LOCALAPPDATA%`.
//! * Someone who can read the PIN off the host screen (shoulder surfing).
//! * Denial of service (flooding, dropping packets, burning PIN attempts to
//!   trigger the lockout) and traffic analysis (packet sizes/timing reveal
//!   activity, e.g. frame rate and bitrate).
//! * Compromise of a paired TV; mitigated only by revocation
//!   ([`devices::PairedDevices::remove`]), which the host must pair with
//!   closing that device's live sessions.
//! * Forward secrecy of media beyond that of the TLS session that delivered
//!   the key (the key is per session and never reused).
//! * The UDP source address is not authenticated; only sealed payloads are
//!   trusted (the host learns the client address from its first sealed
//!   datagram and must re-learn only from authenticated datagrams).
//!
//! Integration into `veylith-host` and the Android client is pending (see
//! SECURITY.md); this crate does not open sockets for media or bind ports.

pub mod devices;
pub mod framing;
pub mod identity;
pub mod media;
pub mod media_link;
pub mod pairing;
pub mod tls;

pub use identity::{Fingerprint, Identity};
/// Re-export so integrators use the exact rustls version this crate builds with.
pub use rustls;

/// Protocol version announced in `HELLO_OK`.
pub const PROTOCOL_VERSION: u32 = 1;
/// Control (TCP) and media (UDP) port.
pub const DEFAULT_PORT: u16 = 48100;

#[cfg(test)]
pub(crate) mod test_util {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    static N: AtomicU32 = AtomicU32::new(0);

    /// Unique, not yet existing directory under the OS temp dir.
    pub fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "gs-sec-{tag}-{}-{}-{nanos}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ))
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;
    use crate::identity::{CERT_FILE, IdentityError, KEY_FILE};

    #[test]
    fn load_or_create_is_stable_and_validated() {
        let dir = test_util::temp_dir("identity");
        let a = Identity::load_or_create(&dir, "Veylith host").unwrap();
        let b = Identity::load_or_create(&dir, "ignored").unwrap();
        assert_eq!(a.fingerprint(), b.fingerprint());
        assert_eq!(a.fingerprint(), Fingerprint::of(a.cert_der()));
        assert_eq!(a.fingerprint().0, identity::fingerprint(a.cert_der()));
        let hex = a.fingerprint().to_hex();
        assert_eq!(hex.len(), 64);
        assert_eq!(Fingerprint::from_hex(&hex), Some(a.fingerprint()));
        assert_eq!(Fingerprint::from_hex(&hex.to_uppercase()), Some(a.fingerprint()));
        assert!(Fingerprint::from_hex(&hex[1..]).is_none());
        assert!(Fingerprint::from_hex(&"g".repeat(64)).is_none());

        // Key from another identity → mismatch detected.
        let other = test_util::temp_dir("identity-other");
        Identity::load_or_create(&other, "x").unwrap();
        std::fs::copy(other.join(KEY_FILE), dir.join(KEY_FILE)).unwrap();
        assert!(matches!(Identity::load(&dir), Err(IdentityError::KeyMismatch(_))));

        // Only one file present → refuse instead of regenerating.
        std::fs::remove_file(dir.join(CERT_FILE)).unwrap();
        assert!(matches!(
            Identity::load_or_create(&dir, "x"),
            Err(IdentityError::Incomplete(_))
        ));
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(other);
    }

    #[test]
    fn distinct_identities_have_distinct_fingerprints() {
        let a = Identity::generate("a").unwrap();
        let b = Identity::generate("a").unwrap();
        assert_ne!(a.fingerprint(), b.fingerprint());
        // Usable in both TLS roles.
        tls::server_config(&a).unwrap();
        tls::client_config(&b).unwrap();
    }
}
