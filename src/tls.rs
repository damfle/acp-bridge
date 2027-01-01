//! TLS configuration for the bridge → ACP server WebSocket connection.
//!
//! `wss://` URLs work out of the box: the server certificate is verified
//! against the webpki (Mozilla) root store. For a server behind a private
//! PKI, [`TlsConfig::ca_cert`] adds a PEM CA bundle on top of those roots.
//! There is no client-certificate (mTLS) support: authentication, when
//! needed, is layered on top of the transport (headers, query parameters, or
//! WebSocket subprotocols) and passes through the bridge untouched.

use crate::error::{Error, Result};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// TLS settings for the bridge → ACP server WebSocket connection
///
/// The single field is optional; the default config means `wss://` with the
/// webpki (Mozilla) roots only.
///
/// # Examples
///
/// ```
/// use acp_bridge::tls::TlsConfig;
/// use std::path::PathBuf;
///
/// let tls = TlsConfig { ca_cert: Some(PathBuf::from("/etc/pki/acme-ca.pem")) };
/// assert!(tls.is_enabled());
///
/// let plain = TlsConfig::default();
/// assert!(!plain.is_enabled());
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TlsConfig {
    /// PEM CA certificate bundle trusted in addition to the webpki roots
    pub ca_cert: Option<PathBuf>,
}

impl TlsConfig {
    /// Whether a custom CA bundle is configured
    ///
    /// # Examples
    ///
    /// ```
    /// use acp_bridge::tls::TlsConfig;
    ///
    /// assert!(!TlsConfig::default().is_enabled());
    /// ```
    pub fn is_enabled(&self) -> bool {
        self.ca_cert.is_some()
    }
}

/// Build the rustls client configuration used for `wss://` connections:
/// the webpki (Mozilla) root store plus an optional extra PEM CA bundle.
///
/// # Errors
///
/// Returns [`Error::TlsFileRead`] if the CA bundle cannot be read,
/// [`Error::TlsCaCertInvalid`] if it is not valid PEM, holds no certificate,
/// or holds a certificate rustls rejects, and [`Error::TlsConfigInvalid`] if
/// the default protocol versions cannot be enabled.
///
/// # Examples
///
/// ```
/// use acp_bridge::tls::{TlsConfig, client_config};
///
/// let config = client_config(&TlsConfig::default()).unwrap();
/// drop(config);
/// ```
pub fn client_config(tls: &TlsConfig) -> Result<Arc<rustls::ClientConfig>> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

    if let Some(ca_path) = &tls.ca_cert {
        let pem = read_file(ca_path)?;
        let path = ca_path.display().to_string();
        let certs: Vec<rustls::pki_types::CertificateDer<'static>> =
            rustls_pemfile::certs(&mut BufReader::new(&pem[..]))
                .collect::<std::result::Result<_, _>>()
                .map_err(|e| Error::TlsCaCertInvalid {
                    path: path.clone(),
                    reason: e.to_string(),
                })?;
        if certs.is_empty() {
            return Err(Error::TlsCaCertInvalid {
                path,
                reason: "no PEM certificate found in file".to_string(),
            });
        }
        for cert in certs {
            roots.add(cert).map_err(|e| Error::TlsCaCertInvalid {
                path: path.clone(),
                reason: e.to_string(),
            })?;
        }
    }

    // Explicit aws-lc-rs provider: ClientConfig::builder() panics when more
    // than one provider is compiled in.
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::TlsConfigInvalid {
            reason: e.to_string(),
        })?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// Read a TLS-related file, mapping I/O errors to [`Error::TlsFileRead`]
fn read_file(path: &Path) -> Result<Vec<u8>> {
    std::fs::read(path).map_err(|source| Error::TlsFileRead {
        path: path.display().to_string(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_builds() {
        client_config(&TlsConfig::default()).expect("default client config builds");
    }

    #[test]
    fn missing_ca_file_is_a_read_error() {
        let tls = TlsConfig {
            ca_cert: Some(PathBuf::from("/nonexistent/ca.pem")),
        };
        assert!(matches!(
            client_config(&tls),
            Err(Error::TlsFileRead { .. })
        ));
    }

    #[test]
    fn invalid_ca_pem_is_rejected() {
        let dir = std::env::temp_dir().join(format!("acp-tls-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ca.pem");
        std::fs::write(&path, b"not a PEM file").unwrap();

        let tls = TlsConfig {
            ca_cert: Some(path.clone()),
        };
        assert!(matches!(
            client_config(&tls),
            Err(Error::TlsCaCertInvalid { .. })
        ));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn empty_ca_pem_is_rejected() {
        let dir = std::env::temp_dir().join(format!("acp-tls-test-empty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ca.pem");
        std::fs::write(&path, b"").unwrap();

        let tls = TlsConfig {
            ca_cert: Some(path.clone()),
        };
        match client_config(&tls) {
            Err(Error::TlsCaCertInvalid { reason, .. }) => {
                assert!(reason.contains("no PEM certificate"));
            }
            other => panic!("expected TlsCaCertInvalid, got {other:?}"),
        }

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn valid_ca_pem_is_accepted() {
        let dir = std::env::temp_dir().join(format!("acp-tls-test-valid-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ca.pem");

        let key = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let cert = params.self_signed(&key).unwrap();
        std::fs::write(&path, cert.pem()).unwrap();

        let tls = TlsConfig {
            ca_cert: Some(path.clone()),
        };
        client_config(&tls).expect("valid CA bundle is accepted");

        std::fs::remove_dir_all(&dir).ok();
    }
}
