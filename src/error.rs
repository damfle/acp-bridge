//! Concrete error type for the bridge library.

use std::path::PathBuf;
use thiserror::Error;

/// Result alias for fallible bridge operations.
pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    /// Wrap a message as an I/O error (agent process, pipes, sockets)
    pub(crate) fn io_other(msg: &str) -> Error {
        Error::Io(std::io::Error::other(msg.to_string()))
    }
}

/// Errors returned by the bridge library.
///
/// # Examples
///
/// ```
/// use acp_bridge::Error;
///
/// let err = Error::NoConnectionId;
/// assert!(err.to_string().contains("initialize"));
/// ```
#[derive(Debug, Error)]
pub enum Error {
    /// The TOML config file could not be read.
    #[error(
        "failed to read config file {path}: {source} \
         (copy config.toml.example to config.toml and fill in the values)"
    )]
    ConfigRead {
        /// Path of the config file that failed to read
        path: String,
        /// Underlying I/O error
        source: std::io::Error,
    },

    /// The TOML config file could not be parsed.
    #[error(
        "failed to parse config file {path}: {source} \
         (copy config.toml.example to config.toml and fill in the values)"
    )]
    ConfigParse {
        /// Path of the config file that failed to parse
        path: String,
        /// Underlying TOML parse error
        source: toml::de::Error,
    },

    /// An I/O error (stdin/stdout, log file, sockets).
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// An HTTP transport error from the ACP backend.
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    /// A JSON (de)serialization error.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// The `initialize` handshake failed.
    #[error("initialize failed with status {status}: {body}")]
    InitializeFailed {
        /// HTTP status returned by the backend
        status: reqwest::StatusCode,
        /// Response body returned by the backend
        body: String,
    },

    /// A POST to the ACP endpoint failed.
    #[error("POST to ACP endpoint failed with status {status}: {body}")]
    PostFailed {
        /// HTTP status returned by the backend
        status: reqwest::StatusCode,
        /// Response body returned by the backend
        body: String,
    },

    /// A message was POSTed before `initialize` established a connection.
    #[error("no connection ID — initialize must be called first")]
    NoConnectionId,

    /// The OTLP span exporter could not be built.
    #[error("failed to build OTLP exporter: {0}")]
    Otlp(#[from] opentelemetry_otlp::ExporterBuildError),

    /// The Prometheus metrics recorder could not be installed.
    #[error("failed to install metrics recorder: {0}")]
    Metrics(#[from] metrics_exporter_prometheus::BuildError),

    /// A TLS-related file (CA bundle, client certificate, client key) could not be read.
    #[error("failed to read TLS file {path}: {source}")]
    TlsFileRead {
        /// Path of the file that failed to read
        path: String,
        /// Underlying I/O error
        source: std::io::Error,
    },

    /// The TLS CA certificate bundle is not valid PEM or contains no certificate.
    #[error("invalid PEM CA certificate bundle in {path}: {reason}")]
    TlsCaCertInvalid {
        /// Path of the CA bundle that failed to parse
        path: String,
        /// Why the bundle was rejected (underlying parse error, or "no PEM
        /// certificate found")
        reason: String,
    },

    /// The TLS client identity (certificate + private key) is not valid PEM.
    #[error("invalid PEM client identity (cert {cert_path}, key {key_path}): {source}")]
    TlsIdentityInvalid {
        /// Path of the client certificate
        cert_path: String,
        /// Path of the client private key
        key_path: String,
        /// Underlying PEM parse error
        source: reqwest::Error,
    },

    /// The mTLS client certificate and private key must be configured together.
    #[error(
        "TLS client certificate and key must be set together \
         (client_cert: {cert:?}, client_key: {key:?})"
    )]
    TlsIdentityIncomplete {
        /// Configured client certificate path, if any
        cert: Option<PathBuf>,
        /// Configured client key path, if any
        key: Option<PathBuf>,
    },

    /// The WebSocket server TLS certificate and private key must be configured
    /// together.
    #[error(
        "WebSocket TLS certificate and key must be set together \
         (tls_cert: {cert:?}, tls_key: {key:?})"
    )]
    WsTlsIdentityIncomplete {
        /// Configured server certificate path, if any
        cert: Option<PathBuf>,
        /// Configured server key path, if any
        key: Option<PathBuf>,
    },

    /// The WebSocket server certificate PEM is invalid or contains no certificate.
    #[error("invalid PEM server certificate in {path}: {reason}")]
    WsTlsCertInvalid {
        /// Path of the certificate file that failed to parse
        path: String,
        /// Why the file was rejected (parse error, or "no PEM certificate found")
        reason: String,
    },

    /// The WebSocket server private key PEM is invalid or unsupported.
    #[error("invalid PEM server private key in {path}: {reason}")]
    WsTlsKeyInvalid {
        /// Path of the key file that failed to parse
        path: String,
        /// Why the file was rejected (parse error, unsupported key type, or
        /// "no supported PEM private key found")
        reason: String,
    },

    /// The rustls server configuration could not be assembled from the loaded
    /// certificate chain and key.
    #[error("failed to build WebSocket TLS server configuration: {reason}")]
    WsTlsServerConfigInvalid {
        /// Underlying rustls error
        reason: String,
    },

    /// The `http` bridge mode requires the ACP agent command to run over stdio.
    #[error(
        "no agent command configured for the http bridge mode \
         (set --command / ACP_AGENT_COMMAND / [http].command in config.toml.example)"
    )]
    AgentCommandMissing,

    /// A WebSocket protocol error on a client connection.
    #[error("WebSocket error: {0}")]
    Ws(#[from] tokio_tungstenite::tungstenite::Error),
}
