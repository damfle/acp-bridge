//! Concrete error type for the bridge library.

use thiserror::Error;

/// Result alias for fallible bridge operations.
pub type Result<T> = std::result::Result<T, Error>;

/// Errors returned by the bridge library.
///
/// # Examples
///
/// ```
/// use acp_bridge::Error;
///
/// let err = Error::MissingUrl;
/// assert!(err.to_string().contains("config.toml.example"));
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

    /// No ACP server URL was configured.
    #[error(
        "no ACP server URL configured \
         (set --url / ACP_URL / url in the config file; \
         copy config.toml.example to config.toml and fill in the values)"
    )]
    MissingUrl,

    /// The ACP server URL does not use the `ws://` or `wss://` scheme.
    #[error("invalid ACP server URL {url:?}: expected a ws:// or wss:// WebSocket endpoint")]
    InvalidUrlScheme {
        /// The rejected URL
        url: String,
    },

    /// An I/O error (stdin/stdout, sockets, signal handlers).
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// A TLS-related file (CA bundle) could not be read.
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

    /// The rustls client configuration could not be assembled.
    #[error("failed to build the TLS client configuration: {reason}")]
    TlsConfigInvalid {
        /// Underlying rustls error
        reason: String,
    },

    /// The OTLP exporter could not be built.
    #[error("failed to build OTLP exporter: {0}")]
    Otlp(#[from] opentelemetry_otlp::ExporterBuildError),

    /// A WebSocket connection or protocol error.
    #[error("WebSocket error: {0}")]
    Ws(#[from] tokio_tungstenite::tungstenite::Error),
}
