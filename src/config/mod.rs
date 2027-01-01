//! Configuration resolution: CLI args > environment variables > TOML file.
//!
//! The TOML file is optional. When present (default path `config.toml` in the
//! current directory, overridable via `--config`), values from lower-precedence
//! sources fill in any options not set by higher-precedence sources.

use crate::error::{Error, Result};
use crate::tls::TlsConfig;
use clap::Parser;
use serde::Deserialize;
use std::path::PathBuf;

/// Command-line arguments (highest precedence)
///
/// # Examples
///
/// ```
/// use clap::Parser;
/// use acp_bridge::config::Args;
///
/// let args = Args::parse_from(["acp-bridge", "--url", "ws://127.0.0.1:8080/acp"]);
/// assert_eq!(args.url.as_deref(), Some("ws://127.0.0.1:8080/acp"));
/// ```
#[derive(Parser, Debug)]
#[command(name = "acp-bridge")]
#[command(about = "Bridge ACP between stdio and WebSocket")]
#[command(
    long_about = "Transparent ACP bridge: newline-delimited JSON-RPC on stdin/stdout (the transport editors like Zed expect) is forwarded to an ACP server over a WebSocket connection (ws:// or wss://), one JSON-RPC message per text frame, and vice versa."
)]
#[command(version)]
pub struct Args {
    /// URL of the ACP server WebSocket endpoint (ws:// or wss://, e.g. ws://127.0.0.1:8080/acp)
    #[arg(short, long, env = "ACP_URL")]
    pub url: Option<String>,

    /// Log level (trace, debug, info, warn, error)
    #[arg(short, long, env = "ACP_LOG_LEVEL")]
    pub log_level: Option<String>,

    /// Path to the log file. Use "stderr" to log to stderr instead.
    #[arg(long, env = "ACP_LOG_FILE")]
    pub log_file: Option<String>,

    /// Path to the TOML config file
    #[arg(long, env = "ACP_CONFIG", default_value = "config.toml")]
    pub config: PathBuf,

    /// OTLP/HTTP endpoint for trace and metric export (e.g. http://localhost:4318).
    /// Telemetry stays local when unset.
    #[arg(long, env = "ACP_OTLP_ENDPOINT")]
    pub otlp_endpoint: Option<String>,

    /// PEM CA certificate bundle trusted in addition to the webpki (Mozilla)
    /// roots (for an ACP server behind a private PKI)
    #[arg(long, env = "ACP_TLS_CA_CERT")]
    pub tls_ca_cert: Option<PathBuf>,
}

/// TOML config file schema (lowest precedence)
#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct FileConfig {
    url: Option<String>,
    log_level: Option<String>,
    log_file: Option<String>,
    otlp_endpoint: Option<String>,
    tls_ca_cert: Option<PathBuf>,
}

/// Resolved configuration after merging all sources
///
/// # Examples
///
/// ```
/// use clap::Parser;
/// use acp_bridge::config::{Args, Config};
///
/// let args = Args::parse_from([
///     "acp-bridge",
///     "--config", "/nonexistent/config.toml",
///     "--url", "wss://agent.internal:8443/acp",
/// ]);
/// let cfg = Config::resolve(args).unwrap();
/// assert_eq!(cfg.url, "wss://agent.internal:8443/acp");
/// assert!(cfg.uses_tls());
/// assert_eq!(cfg.log_level, "info");
/// assert_eq!(cfg.otlp_endpoint, None);
/// ```
#[derive(Debug, Clone)]
pub struct Config {
    /// URL of the ACP server WebSocket endpoint (ws:// or wss://)
    pub url: String,
    /// Log level
    pub log_level: String,
    /// Log file path ("stderr" for stderr)
    pub log_file: String,
    /// OTLP/HTTP endpoint for trace and metric export (None = local only)
    pub otlp_endpoint: Option<String>,
    /// TLS settings for the wss:// connection to the ACP server
    pub tls: TlsConfig,
}

impl Config {
    /// Whether the configured URL is a `wss://` (TLS) endpoint
    ///
    /// # Examples
    ///
    /// ```
    /// use acp_bridge::config::Config;
    /// use acp_bridge::tls::TlsConfig;
    ///
    /// let cfg = Config {
    ///     url: "wss://agent.internal:8443/acp".to_string(),
    ///     log_level: "info".to_string(),
    ///     log_file: "stderr".to_string(),
    ///     otlp_endpoint: None,
    ///     tls: TlsConfig::default(),
    /// };
    /// assert!(cfg.uses_tls());
    ///
    /// let plain = Config {
    ///     url: "ws://127.0.0.1:8080/acp".to_string(),
    ///     log_level: "info".to_string(),
    ///     log_file: "stderr".to_string(),
    ///     otlp_endpoint: None,
    ///     tls: TlsConfig::default(),
    /// };
    /// assert!(!plain.uses_tls());
    /// ```
    pub fn uses_tls(&self) -> bool {
        self.url.starts_with("wss://")
    }

    /// Resolve configuration from CLI args, environment, and TOML file.
    ///
    /// Precedence (highest first): CLI args > env vars > TOML file > defaults.
    ///
    /// # Errors
    ///
    /// Returns an error if the TOML file exists but cannot be read or parsed
    /// (the error message points to `config.toml.example`), if no URL is
    /// configured ([`Error::MissingUrl`]), or if the URL is not a `ws://` or
    /// `wss://` endpoint ([`Error::InvalidUrlScheme`]).
    ///
    /// # Examples
    ///
    /// ```
    /// use clap::Parser;
    /// use acp_bridge::config::{Args, Config};
    ///
    /// // No URL anywhere: resolution fails and points at the example file.
    /// let args = Args::parse_from(["acp-bridge", "--config", "/nonexistent/config.toml"]);
    /// assert!(matches!(Config::resolve(args), Err(acp_bridge::Error::MissingUrl)));
    ///
    /// // A non-WebSocket scheme is rejected.
    /// let args = Args::parse_from([
    ///     "acp-bridge", "--config", "/nonexistent/config.toml",
    ///     "--url", "http://127.0.0.1:3000",
    /// ]);
    /// assert!(matches!(Config::resolve(args), Err(acp_bridge::Error::InvalidUrlScheme { .. })));
    /// ```
    pub fn resolve(args: Args) -> Result<Self> {
        let file_cfg = load_file_config(&args.config)?;

        let url = args.url.or(file_cfg.url).ok_or(Error::MissingUrl)?;
        if !url.starts_with("ws://") && !url.starts_with("wss://") {
            return Err(Error::InvalidUrlScheme { url });
        }

        let log_level = args
            .log_level
            .or(file_cfg.log_level)
            .unwrap_or_else(|| "info".to_string());

        let log_file = args
            .log_file
            .or(file_cfg.log_file)
            .unwrap_or_else(default_log_file);

        let otlp_endpoint = args.otlp_endpoint.or(file_cfg.otlp_endpoint);

        let tls = TlsConfig {
            ca_cert: args.tls_ca_cert.or(file_cfg.tls_ca_cert),
        };

        Ok(Self {
            url,
            log_level,
            log_file,
            otlp_endpoint,
            tls,
        })
    }
}

/// Load the TOML config file if it exists; returns default if missing
fn load_file_config(path: &std::path::Path) -> Result<FileConfig> {
    if !path.exists() {
        return Ok(FileConfig::default());
    }
    let content = std::fs::read_to_string(path).map_err(|e| Error::ConfigRead {
        path: path.display().to_string(),
        source: e,
    })?;
    toml::from_str(&content).map_err(|e| Error::ConfigParse {
        path: path.display().to_string(),
        source: e,
    })
}

/// Default log file path: XDG state dir, falling back to the system temp dir
fn default_log_file() -> String {
    let state_home = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")));
    match state_home {
        Some(dir) => dir
            .join("acp-bridge")
            .join("bridge.log")
            .to_string_lossy()
            .into_owned(),
        None => std::env::temp_dir()
            .join("acp-bridge.log")
            .to_string_lossy()
            .into_owned(),
    }
}

#[cfg(test)]
mod tests;
