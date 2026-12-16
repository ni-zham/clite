//! TLS for the API-SSL transport (rustls).
//!
//! The router's certificate is checked against the system roots, or against the one CA in
//! `tls_ca_file` when it is set (the usual case: a router with its own self-signed CA). Only
//! `tls_insecure_skip_verify` turns the check off.
//!
//! RouterOS's api-ssl service answers with anonymous ciphers when it has no certificate; rustls
//! does not speak those, so the router needs a certificate on its api-ssl service.

use std::sync::Arc;

use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls;
use tokio_rustls::rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use tokio_rustls::rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use tokio_rustls::rustls::{DigitallySignedStruct, SignatureScheme};

use super::config::RouterConfig;

/// ring, the provider the HTTP client already links (as in the server's TLS); its key exchange
/// lacks the post-quantum hybrid, which a router does not offer anyway.
fn provider() -> Arc<CryptoProvider> {
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    Arc::new(provider)
}

/// Accepts any certificate, still checking that the handshake is signed by it.
#[derive(Debug)]
struct SkipVerify(WebPkiSupportedAlgorithms);

impl ServerCertVerifier for SkipVerify {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0)
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_schemes()
    }
}

/// Read every certificate in a PEM file.
pub fn read_ca_file(path: &std::path::Path) -> Result<Vec<CertificateDer<'static>>, String> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(path)
        .map_err(|e| format!("could not read the CA file {}: {e}", path.display()))?
        .collect::<Result<_, _>>()
        .map_err(|e| format!("could not read the CA file {}: {e}", path.display()))?;
    if certs.is_empty() {
        return Err(format!("the CA file {} holds no certificate", path.display()));
    }
    Ok(certs)
}

/// The client configuration for `router`.
pub fn client_config(router: &RouterConfig) -> Result<Arc<rustls::ClientConfig>, String> {
    let provider = provider();
    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS setup failed: {e}"))?;
    if router.tls_insecure_skip_verify {
        let verifier = SkipVerify(provider.signature_verification_algorithms);
        return Ok(Arc::new(
            builder.dangerous().with_custom_certificate_verifier(Arc::new(verifier)).with_no_client_auth(),
        ));
    }
    let mut roots = rustls::RootCertStore::empty();
    if let Some(path) = &router.tls_ca_file {
        for cert in read_ca_file(path)? {
            roots.add(cert).map_err(|e| format!("the CA file {} is not usable: {e}", path.display()))?;
        }
    } else {
        let found = rustls_native_certs::load_native_certs();
        for cert in found.certs {
            let _ = roots.add(cert);
        }
        if roots.is_empty() {
            return Err("no system CA certificates were found; set tls_ca_file for this router".into());
        }
    }
    Ok(Arc::new(builder.with_root_certificates(roots).with_no_client_auth()))
}

/// The name the router's certificate is checked against.
pub fn server_name(router: &RouterConfig) -> Result<ServerName<'static>, String> {
    let name = router.server_name();
    ServerName::try_from(name.clone()).map_err(|_| format!("{name:?} is not a valid TLS server name"))
}
