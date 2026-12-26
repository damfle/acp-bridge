//! Configuration resolution: CLI args > environment variables > TOML file.
//!
//! The TOML file is optional. When present (default path `config.toml` in the
//! current directory, overridable via `--config`), values from lower-precedence
//! sources fill in any options not set by higher-precedence sources.
//!
//! The bridge transport facing the ACP client is selected with a mandatory
//! subcommand: `stdio` (NDJSON over stdin/stdout), `websocket` (ws:// or
//! wss:// server), or `http` (HTTP/SSE endpoint in front of a local ACP
//! agent process speaking stdio). The `websocket` and `http` sections of the
//! TOML file configure those servers.

use crate::error::{Error, Result};
use crate::tls::{TlsConfig, WsTlsConfig};
use clap::Parser;
use serde::Deserialize;
use std::path::PathBuf;

/// Command-line arguments (highest precedence)
///
/// The shared options are global: they may appear before or after the
/// subcommand. The bridge mode itself is the mandatory subcommand.
///
/// # Examples
///
/// ```
/// use clap::Parser;
/// use acp_bridge::config::{Args, ModeArgs};
///
/// let args = Args::parse_from(["acp-bridge", "stdio", "--url", "http://127.0.0.1:3000"]);
/// assert!(matches!(args.mode, ModeArgs::Stdio));
/// ```
#[derive(Parser, Debug)]
#[command(name = "acp-bridge")]
#[command(about = "Bridge ACP over stdio, WebSocket, or HTTP/SSE")]
#[command(
    long_about = "Bridge ACP between transports: `stdio` and `websocket` put the bridge in front of an ACP HTTP/SSE backend; `http` serves the HTTP/SSE endpoint in front of a local stdio agent process."
)]
#[command(version)]
pub struct Args {
    /// URL of the ACP HTTP/SSE backend endpoint
    #[arg(short, long, env = "ACP_URL", global = true)]
    pub url: Option<String>,

    /// Log level (trace, debug, info, warn, error)
    #[arg(short, long, env = "ACP_LOG_LEVEL", global = true)]
    pub log_level: Option<String>,

    /// Path to the log file. Use "stderr" to log to stderr instead.
    #[arg(long, env = "ACP_LOG_FILE", global = true)]
    pub log_file: Option<String>,

    /// Path to the TOML config file
    #[arg(long, env = "ACP_CONFIG", default_value = "config.toml", global = true)]
    pub config: PathBuf,

    /// Port for the health/metrics HTTP server
    #[arg(long, env = "ACP_METRICS_PORT", global = true)]
    pub metrics_port: Option<u16>,

    /// Disable the health/metrics HTTP server
    #[arg(long, env = "ACP_NO_METRICS", global = true)]
    pub no_metrics: bool,

    /// OTLP/HTTP endpoint for trace export (e.g. http://localhost:4318).
    /// Traces stay local when unset.
    #[arg(long, env = "ACP_OTLP_ENDPOINT", global = true)]
    pub otlp_endpoint: Option<String>,

    /// PEM CA certificate bundle trusted in addition to the system roots
    /// (for an ACP backend behind a private PKI)
    #[arg(long, env = "ACP_TLS_CA_CERT", global = true)]
    pub tls_ca_cert: Option<PathBuf>,

    /// PEM client certificate chain for mTLS authentication to the ACP endpoint
    #[arg(long, env = "ACP_TLS_CLIENT_CERT", global = true)]
    pub tls_client_cert: Option<PathBuf>,

    /// PEM private key for the mTLS client certificate
    #[arg(long, env = "ACP_TLS_CLIENT_KEY", global = true)]
    pub tls_client_key: Option<PathBuf>,

    /// Bridge transport to start (mandatory subcommand)
    #[command(subcommand)]
    pub mode: ModeArgs,
}

/// Client-facing bridge transport, selected by subcommand
#[derive(clap::Subcommand, Debug)]
pub enum ModeArgs {
    /// Bridge ACP over stdio: NDJSON on stdin/stdout (editor transports)
    Stdio,
    /// Bridge ACP over WebSocket: serve ws:// or wss:// client connections
    #[command(name = "websocket", visible_alias = "ws")]
    WebSocket(WebSocketArgs),
    /// Serve the ACP HTTP/SSE endpoint in front of a local stdio agent process
    #[command(name = "http", visible_alias = "http-sse")]
    Http(HttpArgs),
}

/// Options for the WebSocket bridge server
#[derive(clap::Args, Debug)]
pub struct WebSocketArgs {
    /// Address to listen on (host:port). Default: 127.0.0.1:8080.
    #[arg(long, env = "ACP_WS_LISTEN")]
    pub listen: Option<String>,

    /// PEM server certificate for wss:// (TLS)
    #[arg(long, env = "ACP_WS_TLS_CERT")]
    pub tls_cert: Option<PathBuf>,

    /// PEM private key for the wss:// server certificate
    #[arg(long, env = "ACP_WS_TLS_KEY")]
    pub tls_key: Option<PathBuf>,
}

/// Options for the HTTP/SSE bridge server (stdio agent in the back)
#[derive(clap::Args, Debug)]
pub struct HttpArgs {
    /// Address to listen on (host:port). Default: 127.0.0.1:8080.
    #[arg(long, env = "ACP_HTTP_LISTEN")]
    pub listen: Option<String>,

    /// Command that starts the ACP agent speaking stdio (required)
    #[arg(long, env = "ACP_AGENT_COMMAND")]
    pub command: Option<String>,

    /// Argument for the agent command (repeatable; values may start with a
    /// dash). ACP_AGENT_ARGS is space-separated.
    #[arg(
        long = "arg",
        env = "ACP_AGENT_ARGS",
        value_delimiter = ' ',
        allow_hyphen_values = true
    )]
    pub args: Vec<String>,
}

/// TOML config file schema (lowest precedence)
#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct FileConfig {
    url: Option<String>,
    log_level: Option<String>,
    log_file: Option<String>,
    metrics_port: Option<u16>,
    no_metrics: Option<bool>,
    otlp_endpoint: Option<String>,
    tls_ca_cert: Option<PathBuf>,
    tls_client_cert: Option<PathBuf>,
    tls_client_key: Option<PathBuf>,
    websocket: WsFileConfig,
    http: HttpFileConfig,
}

/// TOML `[websocket]` section: options for the `websocket` subcommand
#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct WsFileConfig {
    listen: Option<String>,
    tls_cert: Option<PathBuf>,
    tls_key: Option<PathBuf>,
}

/// TOML `[http]` section: options for the `http` subcommand
#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct HttpFileConfig {
    listen: Option<String>,
    command: Option<String>,
    args: Option<Vec<String>>,
}

/// Resolved configuration after merging all sources
///
/// # Examples
///
/// ```
/// use clap::Parser;
/// use acp_bridge::config::{Args, BridgeMode, Config};
///
/// let args = Args::parse_from(["acp-bridge", "--config", "/nonexistent/config.toml", "stdio"]);
/// let cfg = Config::resolve(args).unwrap();
/// assert_eq!(cfg.url, "http://127.0.0.1:3000");
/// assert_eq!(cfg.metrics_port, Some(9090));
/// assert_eq!(cfg.otlp_endpoint, None);
/// assert_eq!(cfg.tls, acp_bridge::tls::TlsConfig::default());
/// assert!(matches!(cfg.mode, BridgeMode::Stdio));
/// ```
#[derive(Debug, Clone)]
pub struct Config {
    /// URL of the ACP HTTP/SSE backend endpoint
    pub url: String,
    /// Log level
    pub log_level: String,
    /// Log file path ("stderr" for stderr)
    pub log_file: String,
    /// Port for the health/metrics HTTP server (None = disabled)
    pub metrics_port: Option<u16>,
    /// OTLP/HTTP endpoint for trace export (None = traces stay local)
    pub otlp_endpoint: Option<String>,
    /// TLS/mTLS settings for the connection to the ACP endpoint
    pub tls: TlsConfig,
    /// Client-facing bridge transport to start
    pub mode: BridgeMode,
}

/// Client-facing bridge transport to run
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeMode {
    /// NDJSON over the process's stdin/stdout
    Stdio,
    /// WebSocket server (ws:// or wss://)
    WebSocket(WsConfig),
    /// HTTP/SSE server in front of a local stdio agent process
    Http(HttpConfig),
}

/// Resolved options for the HTTP/SSE bridge server
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpConfig {
    /// Address to listen on (host:port); the endpoint path is `/acp`
    pub listen: String,
    /// Command that starts the ACP agent speaking stdio
    pub command: String,
    /// Arguments for the agent command
    pub args: Vec<String>,
}

/// Resolved options for the WebSocket bridge server
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsConfig {
    /// Address to listen on (host:port)
    pub listen: String,
    /// Server TLS identity; None means plain ws://
    pub tls: Option<WsTlsConfig>,
}

impl Config {
    /// Resolve configuration from CLI args, environment, and TOML file.
    ///
    /// Precedence (highest first): CLI args > env vars > TOML file > defaults.
    ///
    /// # Errors
    ///
    /// Returns an error if the TOML file exists but cannot be read or parsed;
    /// the error message points to `config.toml.example`. Also returns an error
    /// if the TLS client certificate and key are not configured together.
    ///
    /// # Examples
    ///
    /// ```
    /// use clap::Parser;
    /// use acp_bridge::config::{Args, Config};
    ///
    /// let args = Args::parse_from([
    ///     "acp-bridge",
    ///     "--config",
    ///     "/nonexistent/config.toml",
    ///     "--otlp-endpoint",
    ///     "http://collector:4318",
    ///     "stdio",
    /// ]);
    /// let cfg = Config::resolve(args).unwrap();
    /// assert_eq!(cfg.otlp_endpoint.as_deref(), Some("http://collector:4318"));
    /// ```
    pub fn resolve(args: Args) -> Result<Self> {
        let file_cfg = load_file_config(&args.config)?;

        let url = args
            .url
            .or(file_cfg.url)
            .unwrap_or_else(|| "http://127.0.0.1:3000".to_string());

        let log_level = args
            .log_level
            .or(file_cfg.log_level)
            .unwrap_or_else(|| "info".to_string());

        let log_file = args
            .log_file
            .or(file_cfg.log_file)
            .unwrap_or_else(default_log_file);

        let no_metrics = args.no_metrics || file_cfg.no_metrics.unwrap_or(false);
        let metrics_port = if no_metrics {
            None
        } else {
            Some(args.metrics_port.or(file_cfg.metrics_port).unwrap_or(9090))
        };

        let otlp_endpoint = args.otlp_endpoint.or(file_cfg.otlp_endpoint);

        let tls = TlsConfig {
            ca_cert: args.tls_ca_cert.or(file_cfg.tls_ca_cert),
            client_cert: args.tls_client_cert.or(file_cfg.tls_client_cert),
            client_key: args.tls_client_key.or(file_cfg.tls_client_key),
        };
        tls.validate()?;

        let mode = match args.mode {
            ModeArgs::Stdio => BridgeMode::Stdio,
            ModeArgs::WebSocket(ws) => {
                let tls = match (
                    ws.tls_cert.or(file_cfg.websocket.tls_cert),
                    ws.tls_key.or(file_cfg.websocket.tls_key),
                ) {
                    (Some(cert), Some(key)) => Some(WsTlsConfig { cert, key }),
                    (None, None) => None,
                    (cert, key) => {
                        return Err(Error::WsTlsIdentityIncomplete { cert, key });
                    }
                };
                BridgeMode::WebSocket(WsConfig {
                    listen: ws
                        .listen
                        .or(file_cfg.websocket.listen)
                        .unwrap_or_else(|| "127.0.0.1:8080".to_string()),
                    tls,
                })
            }
            ModeArgs::Http(http) => {
                let command = http
                    .command
                    .or(file_cfg.http.command)
                    .ok_or(Error::AgentCommandMissing)?;
                let args = if http.args.is_empty() {
                    file_cfg.http.args.unwrap_or_default()
                } else {
                    http.args
                };
                BridgeMode::Http(HttpConfig {
                    listen: http
                        .listen
                        .or(file_cfg.http.listen)
                        .unwrap_or_else(|| "127.0.0.1:8080".to_string()),
                    command,
                    args,
                })
            }
        };

        Ok(Self {
            url,
            log_level,
            log_file,
            metrics_port,
            otlp_endpoint,
            tls,
            mode,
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
