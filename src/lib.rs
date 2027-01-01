//! Library crate behind the `acp-bridge` binary.
//!
//! The bridge is a transparent ACP proxy with a single data path:
//!
//! ```text
//! ACP client (e.g. Zed) ══ stdio NDJSON ══► acp-bridge ══ WebSocket ══► ACP server
//! ```
//!
//! Newline-delimited JSON-RPC on stdin/stdout — the transport editors like
//! Zed expect — is forwarded to an ACP server over a WebSocket connection
//! (`ws://` or `wss://`), one JSON-RPC message per text frame, and vice
//! versa; see [`bridge`]. The bridge never inspects or modifies messages:
//! the `initialize` handshake and the session lifecycle are end-to-end
//! between the client and the server, so clients of any ACP protocol version
//! work unchanged.
//!
//! # Getting started
//!
//! ```no_run
//! # async fn run(ws: tokio_tungstenite::WebSocketStream<
//! #     tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
//! # >) -> acp_bridge::Result<()> {
//! use acp_bridge::bridge;
//! use tokio::io::BufReader;
//!
//! bridge::run(
//!     BufReader::new(tokio::io::stdin()),
//!     tokio::io::stdout(),
//!     ws,
//!     std::future::pending(),
//! )
//! .await
//! # }
//! ```
//!
//! # Observability
//!
//! Telemetry is set up once via [`telemetry::init`]: JSON logs (to a file or
//! stderr — never stdout, which is the protocol channel) and, when an OTLP
//! endpoint is configured, traces, metrics, and logs all exported over
//! OTLP/HTTP (`http://` or `https://`, verified against the OS trust store).
//! Call [`telemetry::shutdown`] before exit to flush the exporters.
//!
//! # Transport security
//!
//! `wss://` URLs are verified against the webpki (Mozilla) root store;
//! [`tls::TlsConfig`] adds a private CA bundle on top for servers behind a
//! private PKI. There is no mTLS support: authentication, when needed, is
//! layered on top of the transport and passes through the bridge untouched.

pub mod bridge;
pub mod config;
pub mod error;
pub mod telemetry;
pub mod tls;

pub use error::{Error, Result};
