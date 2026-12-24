use anyhow::Context;
use quinn::{ClientConfig, ServerConfig, TransportConfig};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, Error as TlsError, SignatureScheme};
use std::sync::Arc;
use std::time::Duration;

// Only send new control variants after both peers negotiate their version.
const ADAPTIVE_PROTOCOL: &[u8] = b"prismdesk-v3";
const DISPLAY_PROTOCOL: &[u8] = b"prismdesk-v2";
const LEGACY_PROTOCOL: &[u8] = b"prismdesk-v1";

fn protocols() -> Vec<Vec<u8>> {
    [ADAPTIVE_PROTOCOL, DISPLAY_PROTOCOL, LEGACY_PROTOCOL]
        .map(<[u8]>::to_vec)
        .into()
}

fn protocol(conn: &quinn::Connection) -> Option<Vec<u8>> {
    conn.handshake_data()
        .and_then(|data| data.downcast::<quinn::crypto::rustls::HandshakeData>().ok())
        .and_then(|data| data.protocol)
}

pub fn supports_display_modes(conn: &quinn::Connection) -> bool {
    matches!(protocol(conn).as_deref(), Some(ADAPTIVE_PROTOCOL | DISPLAY_PROTOCOL))
}

pub fn supports_adaptive_refresh(conn: &quinn::Connection) -> bool {
    protocol(conn).as_deref() == Some(ADAPTIVE_PROTOCOL)
}

/// Build a QUIC TransportConfig tuned for ultra-low-latency high-bitrate video streaming.
/// Uses BBR congestion control and tight flow-control windows so Wi-Fi jitter can NEVER
/// build up > 1–2 frames of stale bufferbloat inside QUIC's send/receive queues.
pub fn build_transport_config() -> anyhow::Result<Arc<TransportConfig>> {
    let mut transport = TransportConfig::default();
    transport.keep_alive_interval(Some(Duration::from_secs(5)));
    transport.max_idle_timeout(Some(Duration::from_secs(20).try_into()?));
    transport.congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default()));
    transport.stream_receive_window((192 * 1024u32).into());
    transport.receive_window((512 * 1024u32).into());
    transport.send_window(256 * 1024);
    transport.datagram_receive_buffer_size(Some(2 * 1024 * 1024));
    transport.datagram_send_buffer_size(2 * 1024 * 1024);
    transport.max_concurrent_uni_streams(256u32.into());
    transport.max_concurrent_bidi_streams(32u32.into());
    // Keep MTU conservative so Tailscale (MTU 1280) and relay headers never trigger IP fragmentation.
    transport.initial_mtu(1200);
    transport.mtu_discovery_config(None);
    Ok(Arc::new(transport))
}

/// Generate an ephemeral self-signed TLS 1.3 QUIC server configuration.
/// Peer authentication is enforced at the application layer via SHA-256 salted pairing password
/// inside the TLS 1.3 encrypted QUIC control stream.
pub fn build_server_config() -> anyhow::Result<ServerConfig> {
    let cert = rcgen::generate_simple_self_signed(vec!["prismdesk".to_string()])
        .context("generate ephemeral self-signed TLS cert")?;
    let cert_der = CertificateDer::from(cert.cert.der().to_vec());
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der()));

    let mut crypto = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])?
    .with_no_client_auth()
    .with_single_cert(vec![cert_der], key_der)?;
    crypto.alpn_protocols = protocols();

    let mut server_config = ServerConfig::with_crypto(Arc::new(
        quinn::crypto::rustls::QuicServerConfig::try_from(crypto)?,
    ));
    server_config.transport_config(build_transport_config()?);
    Ok(server_config)
}

/// Build a QUIC TLS 1.3 client config that accepts ephemeral peer certificates while
/// maintaining full TLS 1.3 transport encryption (PFS + AEAD).
pub fn build_client_config() -> anyhow::Result<ClientConfig> {
    let mut crypto = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])?
    .dangerous()
    .with_custom_certificate_verifier(Arc::new(AcceptEphemeralPeerCert))
    .with_no_client_auth();
    crypto.alpn_protocols = protocols();

    let mut client_config = ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(crypto)?,
    ));
    client_config.transport_config(build_transport_config()?);
    Ok(client_config)
}

#[derive(Debug)]
struct AcceptEphemeralPeerCert;

impl ServerCertVerifier for AcceptEphemeralPeerCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::ED25519,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PKCS1_SHA256,
        ]
    }
}
