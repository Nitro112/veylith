//! Long-term identities: ECDSA P-256 key + self-signed X.509 certificate.
//!
//! Identity = SHA-256 of the DER certificate ([`Fingerprint`]). The
//! certificate's own fields (names, validity, self-signature) are not used
//! for any trust decision; peers are authorised purely by fingerprint
//! (PROTOCOL.md v1 §1).
//!
//! Storage: `cert.pem` + `key.pem` (PKCS#8) in a caller-chosen directory
//! (host: `%LOCALAPPDATA%\Veylith\identity\`). The key file relies on
//! the per-user ACL of `%LOCALAPPDATA%`; it is not additionally encrypted
//! (out-of-scope: local attacker with the user's account, SECURITY.md).

use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

pub const CERT_FILE: &str = "cert.pem";
pub const KEY_FILE: &str = "key.pem";

/// SHA-256 of a DER certificate.
pub fn fingerprint(cert_der: &[u8]) -> [u8; 32] {
    let d = ring::digest::digest(&ring::digest::SHA256, cert_der);
    let mut out = [0u8; 32];
    out.copy_from_slice(d.as_ref());
    out
}

/// Certificate fingerprint. `Display` = 64 lowercase hex digits; serialised
/// as that hex string.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Fingerprint(pub [u8; 32]);

impl Fingerprint {
    pub fn of(cert_der: &[u8]) -> Self {
        Self(fingerprint(cert_der))
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn to_hex(&self) -> String {
        self.to_string()
    }

    /// Parses 64 hex digits (either case).
    pub fn from_hex(s: &str) -> Option<Self> {
        let s = s.as_bytes();
        if s.len() != 64 {
            return None;
        }
        let mut out = [0u8; 32];
        for (i, pair) in s.as_chunks::<2>().0.iter().enumerate() {
            let hi = (pair[0] as char).to_digit(16)?;
            let lo = (pair[1] as char).to_digit(16)?;
            out[i] = (hi * 16 + lo) as u8;
        }
        Some(Self(out))
    }

    /// First 8 bytes as hex grouped in fours, for UIs ("1a2b 3c4d …").
    pub fn short(&self) -> String {
        let h = self.to_hex();
        format!("{} {} {} {}", &h[0..4], &h[4..8], &h[8..12], &h[12..16])
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in self.0 {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Fingerprint({self})")
    }
}

impl serde::Serialize for Fingerprint {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_hex())
    }
}

impl<'de> serde::Deserialize<'de> for Fingerprint {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Fingerprint::from_hex(&s)
            .ok_or_else(|| serde::de::Error::custom("fingerprint must be 64 hex digits"))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    #[error("identity I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("certificate/key generation failed: {0}")]
    Generate(#[from] rcgen::Error),
    #[error("invalid PEM in {path}: {msg}")]
    Pem { path: PathBuf, msg: String },
    #[error("private key does not match certificate in {0}")]
    KeyMismatch(PathBuf),
    #[error(
        "incomplete identity in {0}: exactly one of cert.pem/key.pem exists; refusing to overwrite (remove the leftover file to create a new identity, which invalidates all pairings)"
    )]
    Incomplete(PathBuf),
}

/// A long-term identity (certificate + private key).
pub struct Identity {
    cert: CertificateDer<'static>,
    key: PrivatePkcs8KeyDer<'static>,
    fingerprint: Fingerprint,
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Identity")
            .field("fingerprint", &self.fingerprint)
            .finish_non_exhaustive()
    }
}

impl Identity {
    /// Generates a fresh ECDSA P-256 key and self-signed certificate with
    /// `common_name` as subject CN (informational only).
    pub fn generate(common_name: &str) -> Result<Self, IdentityError> {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new())?;
        params.distinguished_name = rcgen::DistinguishedName::new();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, common_name);
        let cert = params.self_signed(&key)?;
        let cert_der = cert.der().clone();
        let key_der = PrivatePkcs8KeyDer::from(key.serialize_der());
        Ok(Self::from_parts(cert_der, key_der))
    }

    fn from_parts(cert: CertificateDer<'static>, key: PrivatePkcs8KeyDer<'static>) -> Self {
        let fingerprint = Fingerprint::of(&cert);
        Self {
            cert,
            key,
            fingerprint,
        }
    }

    /// Loads `cert.pem`/`key.pem` from `dir`, or creates them (and `dir`)
    /// if neither exists. Refuses to touch a directory with only one of the
    /// two files.
    pub fn load_or_create(dir: &Path, common_name: &str) -> Result<Self, IdentityError> {
        let cert_path = dir.join(CERT_FILE);
        let key_path = dir.join(KEY_FILE);
        match (cert_path.exists(), key_path.exists()) {
            (true, true) => Self::load(dir),
            (false, false) => {
                let id = Self::generate(common_name)?;
                id.save(dir)?;
                Ok(id)
            }
            _ => Err(IdentityError::Incomplete(dir.to_path_buf())),
        }
    }

    /// Loads an existing identity and checks that key and certificate match.
    pub fn load(dir: &Path) -> Result<Self, IdentityError> {
        let cert_path = dir.join(CERT_FILE);
        let key_path = dir.join(KEY_FILE);
        let cert_pem = read(&cert_path)?;
        let key_pem = read(&key_path)?;
        let cert = CertificateDer::from_pem_slice(&cert_pem).map_err(|e| IdentityError::Pem {
            path: cert_path.clone(),
            msg: e.to_string(),
        })?;
        let key = PrivatePkcs8KeyDer::from_pem_slice(&key_pem).map_err(|e| IdentityError::Pem {
            path: key_path.clone(),
            msg: e.to_string(),
        })?;
        let id = Self::from_parts(cert, key);
        id.check_key_matches()
            .map_err(|_| IdentityError::KeyMismatch(dir.to_path_buf()))?;
        Ok(id)
    }

    fn check_key_matches(&self) -> Result<(), rustls::Error> {
        self.certified_key(&crate::tls::provider())?.keys_match()
    }

    /// Writes `cert.pem` and `key.pem` into `dir` (created if missing).
    /// Existing files are never overwritten.
    pub fn save(&self, dir: &Path) -> Result<(), IdentityError> {
        fs::create_dir_all(dir).map_err(|e| IdentityError::Io {
            path: dir.to_path_buf(),
            source: e,
        })?;
        // Key first: a crash between the two writes leaves "key without
        // cert", which load_or_create reports instead of silently replacing.
        write_new(&dir.join(KEY_FILE), &pem("PRIVATE KEY", self.key.secret_pkcs8_der()))?;
        write_new(&dir.join(CERT_FILE), &pem("CERTIFICATE", &self.cert))?;
        Ok(())
    }

    pub fn cert_der(&self) -> &CertificateDer<'static> {
        &self.cert
    }

    pub fn fingerprint(&self) -> Fingerprint {
        self.fingerprint
    }

    pub(crate) fn private_key_owned(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(self.key.clone_key())
    }

    pub(crate) fn certified_key(
        &self,
        provider: &rustls::crypto::CryptoProvider,
    ) -> Result<Arc<rustls::sign::CertifiedKey>, rustls::Error> {
        let signer = provider
            .key_provider
            .load_private_key(self.private_key_owned())?;
        Ok(Arc::new(rustls::sign::CertifiedKey::new(
            vec![self.cert.clone()],
            signer,
        )))
    }
}

fn read(path: &Path) -> Result<Vec<u8>, IdentityError> {
    fs::read(path).map_err(|e| IdentityError::Io {
        path: path.to_path_buf(),
        source: e,
    })
}

fn write_new(path: &Path, contents: &str) -> Result<(), IdentityError> {
    let io = |e| IdentityError::Io {
        path: path.to_path_buf(),
        source: e,
    };
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(io)?;
    f.write_all(contents.as_bytes()).map_err(io)?;
    f.sync_all().map_err(io)
}

fn pem(label: &str, der: &[u8]) -> String {
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD.encode(der);
    let mut out = format!("-----BEGIN {label}-----\n");
    for line in b64.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(line).expect("base64 is ascii"));
        out.push('\n');
    }
    out.push_str(&format!("-----END {label}-----\n"));
    out
}
