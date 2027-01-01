//! ACP stdio ↔ WebSocket transport bridge.
//!
//! ```text
//! acp-bridge --url ws://127.0.0.1:8080/acp
//! acp-bridge --url wss://agent.internal:8443/acp --tls-ca-cert /etc/pki/ca.pem
//! ```
//!
//! # Architecture
//!
//! ```text
//! ACP client (e.g. Zed) ══ stdio NDJSON ══► acp-bridge ══ ws/wss frames ══► ACP server
//! ```
//!
//! Each non-blank stdin line is sent as one WebSocket text frame; each
//! incoming text frame is written to stdout as one NDJSON line. The bridge is
//! transparent: the `initialize` handshake, session lifecycle, and ACP
//! protocol version negotiation are end-to-end between the client and the
//! server (see the ACP WebSocket transport RFD — one JSON-RPC message per
//! text frame, binary frames ignored).
//!
//! # Shutdown
//!
//! stdin EOF, a server close frame, SIGTERM, or SIGINT all end the bridge: a
//! WebSocket close frame is sent when the client side goes away first, and
//! telemetry exporters are flushed before exit.
//!
//! Logs are written to a log file (or stderr with `--log-file stderr`),
//! never stdout — stdout is the ACP protocol channel.

use acp_bridge::bridge;
use acp_bridge::config::{Args, Config};
use acp_bridge::telemetry;
use acp_bridge::tls;
use clap::Parser;
use tokio::io::BufReader;
use tokio::signal::unix::{SignalKind, signal};
use tokio_tungstenite::connect_async_tls_with_config;
use tracing::{error, info};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let cfg = Config::resolve(args)?;

    telemetry::init(&cfg.log_file, &cfg.log_level, cfg.otlp_endpoint.as_deref())?;

    info!(
        url = %cfg.url,
        log_file = %cfg.log_file,
        tls = cfg.tls.is_enabled(),
        pid = std::process::id(),
        "Starting acp-bridge"
    );

    let result = run(&cfg).await;

    match &result {
        Ok(()) => info!("Bridge shut down normally"),
        Err(e) => error!(error = %e, "Bridge error"),
    }

    // Flush telemetry exporters before exit, after the final log events so
    // they are exported too.
    telemetry::shutdown();

    result.map_err(anyhow::Error::from)
}

/// Connect to the ACP server and run the stdio ↔ WebSocket bridge until EOF,
/// a server close, or a termination signal.
async fn run(cfg: &Config) -> acp_bridge::Result<()> {
    // TLS connector for wss:// URLs: webpki roots plus an optional private
    // CA bundle. Plain ws:// needs no connector.
    let connector = if cfg.uses_tls() {
        Some(tokio_tungstenite::Connector::Rustls(tls::client_config(
            &cfg.tls,
        )?))
    } else {
        None
    };

    let (ws, response) =
        connect_async_tls_with_config(cfg.url.as_str(), None, false, connector).await?;
    info!(
        connection_id = response
            .headers()
            .get("acp-connection-id")
            .and_then(|v| v.to_str().ok()),
        "Connected to the ACP server"
    );

    // Graceful shutdown on SIGTERM/SIGINT
    let mut sigterm = signal(SignalKind::terminate())?;
    let shutdown = async move {
        tokio::select! {
            _ = sigterm.recv() => info!("SIGTERM received — shutting down"),
            _ = tokio::signal::ctrl_c() => info!("SIGINT received — shutting down"),
        }
    };

    bridge::run(
        BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
        ws,
        shutdown,
    )
    .await
}
