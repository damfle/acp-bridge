//! Library crate behind the `acp-bridge` binary.
//!
//! The bridge is a transparent ACP proxy with three selectable transports:
//!
//! - **stdio** (`acp-bridge stdio`): newline-delimited JSON over
//!   stdin/stdout — the transport editors like Zed expect. Backend: HTTP/SSE.
//! - **WebSocket** (`acp-bridge websocket`): one JSON-RPC message
//!   per text frame on a `ws://` or `wss://` (TLS) server connection — for
//!   remote clients; see [`ws`]. Backend: HTTP/SSE.
//! - **HTTP/SSE** (`acp-bridge http`): the bridge itself serves the
//!   ACP HTTP/SSE endpoint (`POST`/`GET`/`DELETE` on `/acp`) in front of a
//!   locally spawned ACP agent process spoken to over stdio; see [`http`].
//!
//! The first two modes forward each client message as an HTTP POST and
//! stream SSE responses/notifications back; the third inverts the direction.
//!
//! # Protocol versions
//!
//! Clients speaking either ACP version work: v1 (`protocolVersion: 1`) and
//! the v2 draft (`protocolVersion: 2`). The wire surface the bridge relies
//! on — one JSON-RPC message per line/frame, the `initialize` method name,
//! `params.sessionId` for session-scoped SSE routing, and the
//! `acp-connection-id` / `acp-session-id` HTTP headers — is identical in both
//! versions. The backend negotiates the version per connection from the
//! `initialize` request; the bridge only records and logs the negotiated
//! `result.protocolVersion`.
//!
//! # Getting started
//!
//! ```
//! # fn main() -> acp_bridge::Result<()> {
//! # let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
//! # rt.block_on(run())?;
//! # Ok(())
//! # }
//! # async fn run() -> acp_bridge::Result<()> {
//! use acp_bridge::bridge::process_stdin;
//! use acp_bridge::client::build_state;
//! use acp_bridge::server::HealthState;
//! use std::sync::Arc;
//! use tokio::io::BufReader;
//! use tokio::sync::{Mutex, mpsc};
//!
//! // Channel for messages to write to stdout (NDJSON)
//! let (stdout_tx, _stdout_rx) = mpsc::unbounded_channel::<String>();
//! let state = build_state(
//!     "http://127.0.0.1:3000",
//!     &acp_bridge::tls::TlsConfig::default(),
//!     stdout_tx,
//!     HealthState::new(),
//! )?;
//! let sse_handles: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
//!
//! // Feed NDJSON lines through the bridge. Empty input hits EOF immediately.
//! process_stdin(state, sse_handles, BufReader::new(&b""[..])).await?;
//! # Ok(())
//! # }
//! ```
//!
//! # Observability
//!
//! Telemetry is set up once via [`telemetry::init`]: JSON logs (to a file or
//! stderr — never stdout, which is the protocol channel) and, when an OTLP
//! endpoint is configured, W3C-traced spans exported over OTLP/HTTP. The
//! health/metrics server in [`server`] exposes `/healthz`, `/readyz`,
//! `/startupz`, and Prometheus `/metrics`. Call [`telemetry::shutdown`] on
//! SIGTERM to flush exporters.
//!
//! # Transport security
//!
//! The connection to the ACP HTTP/SSE backend supports TLS (`https://` URLs,
//! verified against the system trust roots) and mutual TLS: configure
//! [`tls::TlsConfig`] with a private CA bundle and/or a client certificate
//! and key to authenticate the bridge with a certificate instead of a token.
//! The WebSocket server side supports TLS too: [`tls::WsTlsConfig`] loads a
//! server certificate and key so clients connect over `wss://`.

pub mod bridge;
pub mod client;
pub mod config;
pub mod error;
pub mod http;
pub mod server;
pub mod sse;
pub mod telemetry;
pub mod tls;
pub mod ws;

pub use error::{Error, Result};
