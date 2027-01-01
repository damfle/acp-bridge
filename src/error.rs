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

    /// The PEM CA certificate bundle could not be parsed.
    #[error("invalid PEM CA certificate bundle in {path}: {source}")]
    TlsCaCertParse {
        /// Path of the CA bundle that failed to parse
        path: String,
        /// Underlying PEM parse error
        source: std::io::Error,
    },

    /// The CA certificate bundle contained no PEM certificates.
    #[error("no PEM certificate found in {path}")]
    TlsCaCertEmpty {
        /// Path of the CA bundle that held no certificates
        path: String,
    },

    /// rustls rejected a certificate from the CA bundle.
    #[error("CA certificate in {path} rejected by rustls: {source}")]
    TlsCaCertRejected {
        /// Path of the CA bundle containing the rejected certificate
        path: String,
        /// Underlying rustls error
        source: rustls::Error,
    },

    /// The rustls client configuration could not be assembled.
    #[error("failed to build the TLS client configuration: {source}")]
    TlsConfigInvalid {
        /// Underlying rustls error
        source: rustls::Error,
    },

    /// The OTLP exporter could not be built.
    #[error("failed to build OTLP exporter: {0}")]
    Otlp(#[from] opentelemetry_otlp::ExporterBuildError),

    /// A WebSocket connection or protocol error.
    #[error("WebSocket error: {0}")]
    Ws(#[from] tokio_tungstenite::tungstenite::Error),
}
