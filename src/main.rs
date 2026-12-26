//! ACP transport bridge: a transparent proxy between ACP clients and an
//! ACP HTTP/SSE backend, or in front of a local ACP agent process.
//!
//! The client-facing transport is chosen with a mandatory subcommand:
//!
//! ```text
//! acp-bridge stdio    --url http://127.0.0.1:3000
//! acp-bridge websocket --url http://127.0.0.1:3000 --listen 0.0.0.0:8080 [--tls-cert ... --tls-key ...]
//! acp-bridge http      --listen 0.0.0.0:8080 --command my-acp-agent --arg --acp-stdio
//! ```
//!
//! # Architecture
//!
//! ```text
//! mode stdio:     ACP client (e.g. Zed) ══ stdio NDJSON ══► bridge ── HTTP/SSE ──► ACP backend
//! mode websocket: ACP client (remote)   ══ ws/wss frames ═► bridge ── HTTP/SSE ──► ACP backend
//! mode http:      ACP client (HTTP/SSE) ══ POST/GET/DELETE ► bridge ── stdio NDJSON ─► agent process
//! ```
//!
//! # Protocol handling
//!
//! Both modes are transparent to the ACP protocol version: clients speaking
//! v1 (`protocolVersion: 1`) and the v2 draft (`protocolVersion: 2`) both
//! work, because the wire surface the bridge relies on — the `initialize`
//! method name, `params.sessionId`, and the `acp-connection-id` /
//! `acp-session-id` HTTP headers — is identical in both versions. The
//! backend negotiates the version per connection from the `initialize`
//! request; the bridge records and logs the negotiated version.
//!
//! Per client connection (stdio: the process; WebSocket: each socket; HTTP:
//! each connection ID):
//!
//! 1. **Initialize**: The first message must be an `initialize` JSON-RPC
//!    request. It is POSTed to the HTTP endpoint. The JSON response is
//!    forwarded to the client, and the `acp-connection-id` header value is
//!    stored for subsequent requests.
//!
//! 2. **Connection SSE stream**: After initialize, a GET request opens a
//!    connection-level SSE stream (`text/event-stream`). All server
//!    notifications and responses not scoped to a specific session arrive
//!    on this stream.
//!
//! 3. **Session SSE streams**: When a message references a `sessionId` in
//!    its params, a session-level SSE stream is opened (GET with both
//!    `acp-connection-id` and `acp-session-id` headers).
//!
//! 4. **POST messages**: All subsequent client messages are POSTed to the
//!    HTTP endpoint with the `acp-connection-id` header. The server returns
//!    `202 Accepted`.
//!
//! 5. **Shutdown**: On client disconnect (stdin EOF, WebSocket close, or
//!    HTTP DELETE), a DELETE request closes the backend connection. In `http`
//!    mode the flow is inverted: the bridge serves those very POST/GET/DELETE
//!    semantics itself ([`acp_bridge::http`]) and speaks NDJSON to
//!    a spawned agent process over stdio. SIGTERM/SIGINT also trigger a
//!    graceful shutdown (telemetry is flushed).
//!
//! TLS: `--url https://...` plus the `--tls-*` options secure the backend
//! connection (TLS/mTLS); for the WebSocket transport, `--tls-cert` and
//! `--tls-key` enable `wss://`. The `http` listener is plaintext (front it
//! with a TLS terminator or keep it loopback-only).
//!
//! Logs are written to a log file, never stdout (stdout is the ACP protocol
//! channel in stdio mode). A health/metrics HTTP server runs on a dedicated
//! port (default 9090).

use acp_bridge::bridge::{self, process_stdin};
use acp_bridge::client::build_state;
use acp_bridge::config::{Args, BridgeMode, Config, HttpConfig, WsConfig};
use acp_bridge::http::run_http_server;
use acp_bridge::ws::run_ws_server;
use acp_bridge::{server, telemetry};
use clap::Parser;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;
use tracing::{debug, error, info};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let cfg = Config::resolve(args)?;

    telemetry::init(&cfg.log_file, &cfg.log_level, cfg.otlp_endpoint.as_deref())?;

    info!(
        url = %cfg.url,
        log_file = %cfg.log_file,
        mode = match cfg.mode {
            BridgeMode::Stdio => "stdio",
            BridgeMode::WebSocket(_) => "websocket",
            BridgeMode::Http(_) => "http",
        },
        tls = cfg.tls.is_enabled(),
        mtls = cfg.tls.uses_mtls(),
        pid = std::process::id(),
        "Starting acp-bridge"
    );

    // Install Prometheus metrics
    let metrics_handle = if cfg.metrics_port.is_some() {
        match server::install_metrics() {
            Ok(h) => Some(h),
            Err(e) => {
                error!(error = %e, "Failed to install metrics exporter");
                None
            }
        }
    } else {
        None
    };

    // Start health/metrics server
    let health = server::HealthState::new();
    if let Some(port) = cfg.metrics_port {
        let listener = TcpListener::bind(("0.0.0.0", port)).await?;
        let health_clone = health.clone();
        let mh = metrics_handle.clone();
        tokio::spawn(async move {
            if let Err(e) = server::run_server(listener, health_clone, mh).await {
                error!(error = %e, "Health/metrics server error");
            }
        });
    }

    // Startup: bind the client-facing transport before marking started
    let result = match &cfg.mode {
        BridgeMode::Stdio => run_stdio(&cfg, health.clone()).await,
        BridgeMode::WebSocket(ws) => run_websocket(&cfg, ws, health.clone()).await,
        BridgeMode::Http(http) => run_http(http, health.clone()).await,
    };

    // Flush telemetry exporters before exit
    telemetry::shutdown();

    match result {
        Ok(()) => {
            info!("Bridge shutting down normally");
            Ok(())
        }
        Err(e) => {
            error!(error = %e, "Bridge error");
            Err(e)
        }
    }
}

/// Stdio bridge: NDJSON over stdin/stdout until EOF or a termination signal.
async fn run_stdio(cfg: &Config, health: server::HealthState) -> anyhow::Result<()> {
    // Channel for messages to write to stdout (NDJSON)
    let (stdout_tx, stdout_rx) = mpsc::unbounded_channel::<String>();

    let state = build_state(&cfg.url, &cfg.tls, stdout_tx, health.clone())?;
    info!(endpoint = %state.endpoint, "ACP endpoint");

    // Startup complete: server bound (if enabled), state built
    health.set_started();

    // Spawn stdout writer task
    let stdout_writer = tokio::spawn(stdout_writer_task(stdout_rx));

    // Spawn SSE reader tasks container
    let sse_handles = bridge::SseHandles::default();

    // Graceful shutdown on SIGTERM/SIGINT
    let mut sigterm = signal(SignalKind::terminate())
        .map_err(|e| anyhow::anyhow!("failed to install SIGTERM handler: {e}"))?;

    // Process stdin until EOF or a termination signal
    let stdin_result = tokio::select! {
        result = process_stdin(
            state.clone(),
            sse_handles.clone(),
            BufReader::new(tokio::io::stdin()),
        ) => result,
        _ = sigterm.recv() => {
            info!("SIGTERM received — shutting down");
            Ok(())
        }
        _ = tokio::signal::ctrl_c() => {
            info!("SIGINT received — shutting down");
            Ok(())
        }
    };

    // Abort all SSE tasks
    bridge::abort_sse_streams(&sse_handles).await;

    // Drop our state so the stdout channel closes and the writer can finish
    drop(state);

    // Wait for stdout writer to finish
    let _ = stdout_writer.await;

    stdin_result.map_err(Into::into)
}

/// WebSocket bridge: accept ws:// or wss:// connections until a termination
/// signal arrives; each connection is an independent bridge session.
async fn run_websocket(
    cfg: &Config,
    ws: &WsConfig,
    health: server::HealthState,
) -> anyhow::Result<()> {
    let listener = TcpListener::bind(&ws.listen)
        .await
        .map_err(|e| anyhow::anyhow!("failed to bind WebSocket listener {}: {e}", ws.listen))?;

    health.set_started();

    let sigterm = signal(SignalKind::terminate())
        .map_err(|e| anyhow::anyhow!("failed to install SIGTERM handler: {e}"))?;

    let server = tokio::spawn(run_ws_server(
        listener,
        ws.clone(),
        cfg.url.clone(),
        cfg.tls.clone(),
        health.clone(),
    ));

    wait_for_server(server, sigterm).await
}

/// HTTP/SSE bridge: serve the ACP HTTP/SSE endpoint in front of a local
/// stdio agent process until a termination signal arrives.
async fn run_http(http: &HttpConfig, health: server::HealthState) -> anyhow::Result<()> {
    let listener = TcpListener::bind(&http.listen)
        .await
        .map_err(|e| anyhow::anyhow!("failed to bind HTTP/SSE listener {}: {e}", http.listen))?;

    health.set_started();

    let sigterm = signal(SignalKind::terminate())
        .map_err(|e| anyhow::anyhow!("failed to install SIGTERM handler: {e}"))?;

    let server = tokio::spawn(run_http_server(listener, http.clone(), health.clone()));

    wait_for_server(server, sigterm).await
}

/// Wait for the server task or a termination signal
async fn wait_for_server(
    server: tokio::task::JoinHandle<acp_bridge::Result<()>>,
    mut sigterm: tokio::signal::unix::Signal,
) -> anyhow::Result<()> {
    tokio::select! {
        result = server => {
            match result {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => Err(e.into()),
                Err(e) => Err(e.into()),
            }
        }
        _ = sigterm.recv() => {
            info!("SIGTERM received — shutting down");
            Ok(())
        }
        _ = tokio::signal::ctrl_c() => {
            info!("SIGINT received — shutting down");
            Ok(())
        }
    }
}

/// Stdout writer task: receives NDJSON lines and writes them to stdout
async fn stdout_writer_task(mut rx: mpsc::UnboundedReceiver<String>) {
    let stdout = tokio::io::stdout();
    let mut writer = tokio::io::BufWriter::new(stdout);

    while let Some(line) = rx.recv().await {
        debug!(line = %line, "stdout");
        if let Err(e) = writer.write_all(line.as_bytes()).await {
            error!(error = %e, "Failed to write to stdout");
            break;
        }
        if let Err(e) = writer.write_all(b"\n").await {
            error!(error = %e, "Failed to write newline to stdout");
            break;
        }
        if let Err(e) = writer.flush().await {
            error!(error = %e, "Failed to flush stdout");
            break;
        }
    }

    debug!("stdout writer task finished");
}
