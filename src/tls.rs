//! TLS/mTLS configuration for both TLS surfaces of the bridge:
//!
//! - the client connection to the ACP HTTP/SSE endpoint ([`TlsConfig`]), and
//! - the server side of the WebSocket bridge (`wss://`, [`WsTlsConfig`]).
//!
//! `https://` URLs work out of the box: the client verifies the backend
//! certificate against the system trust roots. For a backend behind a private
//! PKI, [`TlsConfig::ca_cert`] adds a PEM CA bundle on top of the system roots.
//! For mutual TLS, [`TlsConfig::client_cert`] and [`TlsConfig::client_key`]
//! present a PEM client identity to the backend — certificate-based
//! authentication without tokens.

use crate::error::{Error, Result};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// TLS settings for the bridge → ACP backend connection
///
/// All fields are optional; an empty config means plain `http://` or
/// `https://` with the system trust roots.
///
/// # Examples
///
/// ```
/// use acp_bridge::tls::TlsConfig;
/// use std::path::PathBuf;
///
/// let tls = TlsConfig {
///     ca_cert: Some(PathBuf::from("/etc/pki/acme-ca.pem")),
///     client_cert: Some(PathBuf::from("/etc/pki/bridge-client.pem")),
///     client_key: Some(PathBuf::from("/etc/pki/bridge-client-key.pem")),
/// };
/// assert!(tls.is_enabled());
/// assert!(tls.uses_mtls());
/// tls.validate().unwrap();
///
/// let plain = TlsConfig::default();
/// assert!(!plain.is_enabled());
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TlsConfig {
    /// PEM CA certificate bundle trusted in addition to the system roots
    pub ca_cert: Option<PathBuf>,
    /// PEM client certificate chain presented to the backend (mTLS)
    pub client_cert: Option<PathBuf>,
    /// PEM private key matching `client_cert`
    pub client_key: Option<PathBuf>,
}

impl TlsConfig {
    /// Whether any TLS option is set
    ///
    /// # Examples
    ///
    /// ```
    /// use acp_bridge::tls::TlsConfig;
    ///
    /// assert!(!TlsConfig::default().is_enabled());
    /// ```
    pub fn is_enabled(&self) -> bool {
        self.ca_cert.is_some() || self.client_cert.is_some() || self.client_key.is_some()
    }

    /// Whether a client identity (mTLS) is configured
    ///
    /// # Examples
    ///
    /// ```
    /// use acp_bridge::tls::TlsConfig;
    /// use std::path::PathBuf;
    ///
    /// let tls = TlsConfig {
    ///     client_cert: Some(PathBuf::from("c.pem")),
    ///     client_key: Some(PathBuf::from("k.pem")),
    ///     ..TlsConfig::default()
    /// };
    /// assert!(tls.uses_mtls());
    /// ```
    pub fn uses_mtls(&self) -> bool {
        self.client_cert.is_some() && self.client_key.is_some()
    }

    /// Validate the configuration
    ///
    /// The client certificate and private key must come in pairs.
    ///
    /// # Errors
    ///
    /// Returns [`Error::TlsIdentityIncomplete`] if only one of the client
    /// certificate / private key is set.
    ///
    /// # Examples
    ///
    /// ```
    /// use acp_bridge::tls::TlsConfig;
    /// use std::path::PathBuf;
    ///
    /// let tls = TlsConfig {
    ///     client_cert: Some(PathBuf::from("c.pem")),
    ///     ..TlsConfig::default()
    /// };
    /// assert!(tls.validate().is_err());
    /// ```
    pub fn validate(&self) -> Result<()> {
        match (&self.client_cert, &self.client_key) {
            (Some(_), None) | (None, Some(_)) => Err(Error::TlsIdentityIncomplete {
                cert: self.client_cert.clone(),
                key: self.client_key.clone(),
            }),
            _ => Ok(()),
        }
    }

    /// Apply the TLS settings to a reqwest client builder
    ///
    /// Forces the rustls backend, merges the CA bundle into the trust roots,
    /// and sets the client identity when both certificate and key are present.
    ///
    /// # Errors
    ///
    /// Returns an error if the configuration is invalid
    /// ([`Error::TlsIdentityIncomplete`]), if a file cannot be read
    /// ([`Error::TlsFileRead`]), or if a PEM cannot be parsed
    /// ([`Error::TlsCaCertInvalid`], [`Error::TlsIdentityInvalid`]).
    ///
    /// # Examples
    ///
    /// ```
    /// use acp_bridge::tls::TlsConfig;
    ///
    /// let builder = TlsConfig::default().apply(reqwest::Client::builder()).unwrap();
    /// let client = builder.build().unwrap();
    /// drop(client);
    /// ```
    pub fn apply(&self, builder: reqwest::ClientBuilder) -> Result<reqwest::ClientBuilder> {
        self.validate()?;
        let mut builder = builder.tls_backend_rustls();

        if let Some(ca_path) = &self.ca_cert {
            let pem = read_file(ca_path)?;
            let path = ca_path.display().to_string();
            let certs = reqwest::Certificate::from_pem_bundle(&pem).map_err(|source| {
                Error::TlsCaCertInvalid {
                    reason: source.to_string(),
                    path: path.clone(),
                }
            })?;
            if certs.is_empty() {
                return Err(Error::TlsCaCertInvalid {
                    path,
                    reason: "no PEM certificate found in file".to_string(),
                });
            }
            builder = builder.tls_certs_merge(certs);
        }

        if let (Some(cert_path), Some(key_path)) = (&self.client_cert, &self.client_key) {
            let cert_pem = read_file(cert_path)?;
            let key_pem = read_file(key_path)?;
            // Identity::from_pem expects one PEM buffer holding key + cert chain
            let mut combined = key_pem;
            combined.extend_from_slice(&cert_pem);
            let identity = reqwest::Identity::from_pem(&combined).map_err(|source| {
                Error::TlsIdentityInvalid {
                    cert_path: cert_path.display().to_string(),
                    key_path: key_path.display().to_string(),
                    source,
                }
            })?;
            builder = builder.identity(identity);
        }

        Ok(builder)
    }
}

/// Read a TLS-related file, mapping I/O errors to [`Error::TlsFileRead`]
fn read_file(path: &Path) -> Result<Vec<u8>> {
    std::fs::read(path).map_err(|source| Error::TlsFileRead {
        path: path.display().to_string(),
        source,
    })
}

/// TLS settings for the WebSocket bridge server (`wss://`)
///
/// A PEM server certificate chain and the matching PEM private key, required
/// together. When absent, the WebSocket server listens in plain `ws://`.
///
/// # Examples
///
/// ```
/// use acp_bridge::tls::WsTlsConfig;
/// use std::path::PathBuf;
///
/// let tls = WsTlsConfig {
///     cert: PathBuf::from("/etc/pki/ws-server.pem"),
///     key: PathBuf::from("/etc/pki/ws-server-key.pem"),
/// };
/// // Loading needs real PEM files; an unset configuration simply means plain ws.
/// assert!(tls.cert != tls.key);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsTlsConfig {
    /// PEM server certificate chain presented to WebSocket clients
    pub cert: PathBuf,
    /// PEM private key matching `cert` (PKCS#8, PKCS#1, or SEC1)
    pub key: PathBuf,
}

impl WsTlsConfig {
    /// Load the certificate chain and private key into a rustls server config
    ///
    /// Client certificate verification is not performed (`with_no_client_auth`);
    /// the WebSocket listener authenticates itself to clients only.
    ///
    /// # Errors
    ///
    /// Returns [`Error::TlsFileRead`] if a file cannot be read,
    /// [`Error::WsTlsCertInvalid`] / [`Error::WsTlsKeyInvalid`] if a PEM cannot
    /// be parsed or holds no usable certificate / supported private key, and
    /// [`Error::WsTlsServerConfigInvalid`] if rustls rejects the pair (for
    /// example a key that does not match the certificate).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # fn main() -> acp_bridge::Result<()> {
    /// use acp_bridge::tls::WsTlsConfig;
    /// use std::path::PathBuf;
    ///
    /// let tls = WsTlsConfig {
    ///     cert: PathBuf::from("/etc/pki/ws-server.pem"),
    ///     key: PathBuf::from("/etc/pki/ws-server-key.pem"),
    /// };
    /// let server_config = tls.load()?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn load(&self) -> Result<Arc<rustls::ServerConfig>> {
        let certs = load_cert_chain(&self.cert)?;
        let key = load_private_key(&self.key)?;

        // Explicit aws-lc-rs provider: ServerConfig::builder() is deprecated
        // in rustls 0.23.49 in favor of builder_with_provider().
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| Error::WsTlsServerConfigInvalid {
                reason: e.to_string(),
            })?
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(|e| Error::WsTlsServerConfigInvalid {
                reason: e.to_string(),
            })?;
        Ok(Arc::new(config))
    }
}

/// Load a PEM certificate chain from `path`
fn load_cert_chain(path: &Path) -> Result<Vec<rustls::pki_types::CertificateDer<'static>>> {
    let pem = read_file(path)?;
    let mut reader = BufReader::new(&pem[..]);
    let certs: Result<Vec<_>> = rustls_pemfile::certs(&mut reader)
        .map(|c| {
            c.map_err(|e| Error::WsTlsCertInvalid {
                path: path.display().to_string(),
                reason: e.to_string(),
            })
        })
        .collect();
    let certs = certs?;
    if certs.is_empty() {
        return Err(Error::WsTlsCertInvalid {
            path: path.display().to_string(),
            reason: "no PEM certificate found in file".to_string(),
        });
    }
    Ok(certs)
}

/// Load the first supported PEM private key (PKCS#8, PKCS#1 RSA, or SEC1 EC) from `path`
fn load_private_key(path: &Path) -> Result<rustls::pki_types::PrivateKeyDer<'static>> {
    let pem = read_file(path)?;
    let mut reader = BufReader::new(&pem[..]);
    loop {
        match rustls_pemfile::read_one(&mut reader).map_err(|e| Error::WsTlsKeyInvalid {
            path: path.display().to_string(),
            reason: e.to_string(),
        })? {
            Some(rustls_pemfile::Item::Pkcs8Key(k)) => {
                return Ok(rustls::pki_types::PrivateKeyDer::Pkcs8(k));
            }
            Some(rustls_pemfile::Item::Pkcs1Key(k)) => {
                return Ok(rustls::pki_types::PrivateKeyDer::Pkcs1(k));
            }
            Some(rustls_pemfile::Item::Sec1Key(k)) => {
                return Ok(rustls::pki_types::PrivateKeyDer::Sec1(k));
            }
            Some(_) => continue,
            None => {
                return Err(Error::WsTlsKeyInvalid {
                    path: path.display().to_string(),
                    reason: "no supported PEM private key found (PKCS#8, PKCS#1, SEC1)".to_string(),
                });
            }
        }
    }
}

#[cfg(test)]
mod tests;
