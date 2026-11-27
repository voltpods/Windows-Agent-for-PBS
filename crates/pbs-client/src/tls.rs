//! TLS setup: system trust store, or a pinned SHA-256 certificate fingerprint
//! (PBS installs use self-signed certificates by default).

use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, Error as TlsError, RootCertStore, SignatureScheme};

use crate::blob::sha256;

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// How the server certificate is verified.
#[derive(Clone)]
pub enum TrustMode {
    /// Accept exactly the certificate with this SHA-256 fingerprint.
    Pinned([u8; 32]),
    /// Use the Windows certificate store (for properly signed certificates).
    System,
    /// Accept anything, recording the leaf certificate (fingerprint discovery only).
    Capture(Arc<Mutex<Option<Vec<u8>>>>),
}

#[derive(Debug)]
struct PinnedVerifier {
    expected: [u8; 32],
    algs: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for PinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let fp = sha256(end_entity.as_ref());
        if fp == self.expected {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(TlsError::General(format!(
                "certificate fingerprint mismatch: server presented {}, expected {}",
                agent_common::util_fs::format_fingerprint(&fp),
                agent_common::util_fs::format_fingerprint(&self.expected)
            )))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

#[derive(Debug)]
struct CaptureVerifier {
    slot: Arc<Mutex<Option<Vec<u8>>>>,
    algs: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for CaptureVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        *self.slot.lock().unwrap() = Some(end_entity.as_ref().to_vec());
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

/// Build a rustls client configuration for the given trust mode.
pub fn client_config(mode: &TrustMode) -> Result<Arc<ClientConfig>> {
    let provider = provider();
    let algs = provider.signature_verification_algorithms;
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .context("TLS setup failed")?;

    let mut config = match mode {
        TrustMode::Pinned(fp) => builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinnedVerifier { expected: *fp, algs }))
            .with_no_client_auth(),
        TrustMode::Capture(slot) => builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(CaptureVerifier { slot: slot.clone(), algs }))
            .with_no_client_auth(),
        TrustMode::System => {
            let mut roots = RootCertStore::empty();
            let native = rustls_native_certs::load_native_certs();
            for cert in native.certs {
                let _ = roots.add(cert);
            }
            builder.with_root_certificates(roots).with_no_client_auth()
        }
    };
    // HTTP/1.1 only: the backup protocol upgrades an HTTP/1.1 connection to HTTP/2.
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

/// Extract a printable subject from a DER certificate (best effort, for display only).
pub fn describe_certificate(der: &[u8]) -> String {
    // Find the CN (OID 2.5.4.3 = 55 04 03) and read the following string.
    let oid = [0x55u8, 0x04, 0x03];
    let mut names = Vec::new();
    let mut i = 0;
    while i + 5 < der.len() {
        if der[i..i + 3] == oid {
            let tag = der[i + 3];
            let len = der[i + 4] as usize;
            if matches!(tag, 0x0c | 0x13 | 0x16) && i + 5 + len <= der.len() {
                if let Ok(s) = std::str::from_utf8(&der[i + 5..i + 5 + len]) {
                    names.push(s.to_string());
                }
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    // Issuer comes before subject in the certificate; the last CN is the subject.
    names.pop().map(|cn| format!("CN={cn}")).unwrap_or_else(|| "unknown subject".into())
}
