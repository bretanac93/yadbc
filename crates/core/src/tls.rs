//! TLS for Postgres: which server certificates to trust, and client certificates.

use std::sync::{Arc, LazyLock};

/// Which server certificates a TLS connection accepts.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trust {
    /// Mozilla's root CAs, checked like libpq's `verify-full`.
    #[default]
    System,
    /// Also trust the certificates in this PEM file: a private CA, or the
    /// server's own self-signed certificate.
    CaFile(String),
    /// Encrypt but accept any certificate. Open to man-in-the-middle attacks.
    Insecure,
}

pub(crate) type Tls = tokio_postgres_rustls::MakeRustlsConnect;

/// A client certificate for servers that ask for one (libpq's `sslcert`/`sslkey`): PEM files.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ClientCert {
    pub cert: String,
    pub key: String,
}

impl ClientCert {
    fn load(&self) -> Result<(Vec<rustls::pki_types::CertificateDer<'static>>, rustls::pki_types::PrivateKeyDer<'static>), String> {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
        let certs = CertificateDer::pem_file_iter(&self.cert)
            .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
            .map_err(|e| format!("Client certificate {}: {e}", self.cert))?;
        if certs.is_empty() {
            return Err(format!("Client certificate {}: no certificate found", self.cert));
        }
        // PKCS#8, PKCS#1 or SEC1; an encrypted key isn't supported.
        let key = PrivateKeyDer::from_pem_file(&self.key).map_err(|e| format!("Client key {}: {e}", self.key))?;
        Ok((certs, key))
    }
}

pub(crate) fn tls(trust: &Trust, client: Option<&ClientCert>) -> Result<Tls, String> {
    use rustls::pki_types::{CertificateDer, pem::PemObject};
    static SYSTEM: LazyLock<Tls> = LazyLock::new(|| {
        let config = config_builder().expect("rustls config").with_root_certificates(system_roots());
        Tls::new(config.with_no_client_auth())
    });
    let with_client = |config: rustls::ConfigBuilder<rustls::ClientConfig, rustls::client::WantsClientCert>| match client {
        None => Ok(config.with_no_client_auth()),
        Some(client) => {
            let (certs, key) = client.load()?;
            config.with_client_auth_cert(certs, key).map_err(|e| format!("Client certificate: {e}"))
        }
    };
    let verifier = match trust {
        Trust::System if client.is_none() => return Ok(SYSTEM.clone()),
        Trust::System => return Ok(Tls::new(with_client(config_builder()?.with_root_certificates(system_roots()))?)),
        Trust::Insecure => CertVerifier { webpki: None, pinned: vec![], provider: provider() },
        Trust::CaFile(path) => {
            let read_err = |e: rustls::pki_types::pem::Error| format!("CA file {path}: {e}");
            let pinned = CertificateDer::pem_file_iter(path)
                .map_err(read_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(read_err)?;
            if pinned.is_empty() {
                return Err(format!("CA file {path}: no certificates found"));
            }
            let mut roots = system_roots();
            roots.add_parsable_certificates(pinned.iter().cloned());
            let webpki = rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider())
                .build()
                .map_err(|e| e.to_string())?;
            CertVerifier { webpki: Some(webpki), pinned, provider: provider() }
        }
    };
    let config = config_builder()?.dangerous().with_custom_certificate_verifier(Arc::new(verifier));
    Ok(Tls::new(with_client(config)?))
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

fn config_builder() -> Result<rustls::ConfigBuilder<rustls::ClientConfig, rustls::WantsVerifier>, String> {
    rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())
}

fn system_roots() -> rustls::RootCertStore {
    rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned())
}

/// Verifier for `Trust::CaFile` and `Trust::Insecure`.
///
/// A server presenting one of the `pinned` certificates is accepted as is:
/// that covers the common self-signed server cert, which is marked as a CA and
/// so is refused as a server cert by normal chain checks even when trusted.
/// Anything else goes through `webpki`; with no `webpki` (Insecure) every
/// certificate is accepted. Handshake signatures are always checked.
#[derive(Debug)]
struct CertVerifier {
    webpki: Option<Arc<rustls::client::WebPkiServerVerifier>>,
    pinned: Vec<rustls::pki_types::CertificateDer<'static>>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for CertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        intermediates: &[rustls::pki_types::CertificateDer<'_>],
        server_name: &rustls::pki_types::ServerName<'_>,
        ocsp: &[u8],
        now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if self.pinned.iter().any(|c| c.as_ref() == end_entity.as_ref()) {
            return Ok(rustls::client::danger::ServerCertVerified::assertion());
        }
        match &self.webpki {
            Some(v) => v.verify_server_cert(end_entity, intermediates, server_name, ocsp, now),
            None => Ok(rustls::client::danger::ServerCertVerified::assertion()),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

