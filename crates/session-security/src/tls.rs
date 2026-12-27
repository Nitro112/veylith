//! TLS 1.3 control channel (PROTOCOL.md v1 §1): rustls with the `ring`
//! provider, mutual certificate authentication, blocking `std::net` streams.
//!
//! Both verifiers accept any well-formed certificate during the handshake;
//! rustls still verifies the peer's CertificateVerify signature over the
//! handshake transcript with the certificate's public key, so after the
//! handshake the peer provably holds the private key of the certificate it
//! presented. The application then authorises the peer by
//! [`peer_fingerprint`] (paired-device list on the host, pinned host on the
//! client). Certificate names, validity periods, extensions and the
//! self-signature are deliberately ignored: they carry no trust here.
//!
//! Session resumption is disabled so every connection performs a full mutual
//! handshake and the peer certificate is always fresh.

use std::io;
use std::net::TcpStream;
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::ParsedCertificate;
use rustls::{
    ClientConfig, ClientConnection, CommonState, DigitallySignedStruct, DistinguishedName,
    ServerConfig, ServerConnection, SignatureScheme, StreamOwned,
};

use crate::identity::{Fingerprint, Identity};

/// SNI name the client sends. Not verified (identity is the fingerprint).
pub const SERVER_NAME: &str = "veylith-host";

pub type ServerStream = StreamOwned<ServerConnection, TcpStream>;
pub type ClientStream = StreamOwned<ClientConnection, TcpStream>;

/// The crypto provider used everywhere in this crate (`ring`; aws-lc-rs is
/// not compiled in: it needs CMake/NASM to build).
///
/// rustls ≥ 0.23.48 marks the ring provider deprecated because it lacks the
/// post-quantum hybrid key exchange (X25519MLKEM768) that aws-lc-rs offers.
/// Accepted: aws-lc-rs needs CMake/NASM here, and classical X25519/P-256
/// ECDHE is what Android's TLS stack negotiates anyway. Revisit if the build
/// environment gains aws-lc-rs.
#[allow(deprecated)]
pub fn provider() -> CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// Accepts any well-formed peer certificate; signatures are still verified.
#[derive(Debug)]
struct AcceptAnyCert {
    algs: WebPkiSupportedAlgorithms,
}

impl AcceptAnyCert {
    fn new(provider: &CryptoProvider) -> Self {
        Self {
            algs: provider.signature_verification_algorithms,
        }
    }

    fn check_well_formed(end_entity: &CertificateDer<'_>) -> Result<(), rustls::Error> {
        ParsedCertificate::try_from(end_entity).map(|_| ())
    }

    fn tls13(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algs)
    }
}

fn tls12_refused() -> rustls::Error {
    // Unreachable in practice: both configs are TLS 1.3 only.
    rustls::Error::General("TLS 1.2 is not supported".into())
}

impl ServerCertVerifier for AcceptAnyCert {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Self::check_well_formed(end_entity)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(tls12_refused())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.tls13(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

impl ClientCertVerifier for AcceptAnyCert {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        Self::check_well_formed(end_entity)?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(tls12_refused())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.tls13(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

/// Host-side config: TLS 1.3 only, client certificate required, no
/// resumption.
pub fn server_config(identity: &Identity) -> Result<Arc<ServerConfig>, rustls::Error> {
    let provider = provider();
    let verifier = Arc::new(AcceptAnyCert::new(&provider));
    let mut cfg = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![identity.cert_der().clone()], identity.private_key_owned())?;
    cfg.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    cfg.send_tls13_tickets = 0;
    Ok(Arc::new(cfg))
}

/// Client-side config: TLS 1.3 only, presents `identity`, no resumption.
pub fn client_config(identity: &Identity) -> Result<Arc<ClientConfig>, rustls::Error> {
    let provider = provider();
    let verifier = Arc::new(AcceptAnyCert::new(&provider));
    let mut cfg = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(vec![identity.cert_der().clone()], identity.private_key_owned())?;
    cfg.resumption = rustls::client::Resumption::disabled();
    Ok(Arc::new(cfg))
}

/// Fingerprint of the peer's end-entity certificate, once the handshake has
/// delivered it. Works for both `ServerConnection` and `ClientConnection`
/// (deref coercion to `CommonState`), and for `&stream.conn`.
pub fn peer_fingerprint(conn: &CommonState) -> Option<Fingerprint> {
    conn.peer_certificates()
        .and_then(|c| c.first())
        .map(|c| Fingerprint::of(c))
}

/// Server side: runs the TLS handshake on an accepted socket (blocking) and
/// returns the stream. Use socket timeouts to bound the handshake time.
pub fn accept(config: &Arc<ServerConfig>, mut tcp: TcpStream) -> io::Result<ServerStream> {
    let mut conn = ServerConnection::new(config.clone()).map_err(io::Error::other)?;
    handshake(&mut conn, &mut tcp)?;
    Ok(StreamOwned::new(conn, tcp))
}

/// Client side: runs the TLS handshake on a connected socket (blocking).
///
/// With TLS 1.3 the server checks the client certificate after the client
/// has finished, so a server-side rejection surfaces on the first read.
pub fn connect(config: &Arc<ClientConfig>, mut tcp: TcpStream) -> io::Result<ClientStream> {
    let name = ServerName::try_from(SERVER_NAME).expect("static DNS name");
    let mut conn = ClientConnection::new(config.clone(), name).map_err(io::Error::other)?;
    handshake(&mut conn, &mut tcp)?;
    Ok(StreamOwned::new(conn, tcp))
}

fn handshake<D: rustls::SideData>(
    conn: &mut rustls::ConnectionCommon<D>,
    tcp: &mut TcpStream,
) -> io::Result<()> {
    let _ = tcp.set_nodelay(true);
    while conn.is_handshaking() {
        conn.complete_io(tcp)?;
    }
    while conn.wants_write() {
        conn.write_tls(tcp)?;
    }
    Ok(())
}
