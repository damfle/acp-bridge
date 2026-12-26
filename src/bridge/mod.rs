//! Core bridge logic: transport-independent processing of ACP JSON-RPC
//! messages against an ACP HTTP/SSE backend.
//!
//! The bridge serves two client-facing transports, both implemented on top of
//! the same pipeline defined here:
//!
//! - **stdio** ([`process_stdin`]): newline-delimited JSON over the process's
//!   stdin/stdout (the transport editors like Zed expect).
//! - **WebSocket** ([`crate::ws`]): one JSON-RPC message per text frame; each
//!   connection drives its own [`BridgeState`].
//!
//! Per message, the pipeline mirrors what the stdio bridge does: the first
//! `initialize` request is POSTed and opens the connection-level SSE stream;
//! messages referencing a `sessionId` open a session-level SSE stream on
//! first sight; everything else is POSTed with the connection (and optional
//! session) headers. Backend responses and notifications arrive on the SSE
//! streams and are forwarded to the transport's outbound channel.

mod backend;

use crate::error::Result;
use crate::server::HealthState;
use crate::sse::extract_session_id;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::Arc;
use tokio::io::AsyncBufReadExt;
use tokio::sync::{Mutex, mpsc};
use tracing::{debug, warn};

/// Shared bridge state
///
/// # Examples
///
/// ```
/// use acp_bridge::bridge::BridgeState;
/// use acp_bridge::server::HealthState;
/// use tokio::sync::mpsc;
///
/// let (tx, _rx) = mpsc::unbounded_channel();
/// let http = reqwest::Client::new();
/// let state = BridgeState::new(http, "http://127.0.0.1:3000/acp".to_string(), tx, HealthState::new());
/// assert_eq!(state.endpoint, "http://127.0.0.1:3000/acp");
/// ```
pub struct BridgeState {
    /// HTTP client
    pub(crate) http: reqwest::Client,
    /// Base URL of the ACP endpoint (e.g., http://127.0.0.1:3000/acp)
    pub endpoint: String,
    /// Connection ID received from the initialize response
    connection_id: Mutex<Option<String>>,
    /// ACP protocol version negotiated in the initialize response
    /// (`result.protocolVersion`: 1 for v1 clients, 2 for v2 draft clients)
    negotiated_version: Mutex<Option<u16>>,
    /// Session IDs for which an SSE stream has been opened
    open_sessions: Mutex<HashSet<String>>,
    /// Sender for messages to write to the client transport (stdout, WebSocket)
    pub(crate) stdout_tx: mpsc::UnboundedSender<String>,
    /// Shared health state; marked ready after a successful initialize
    pub(crate) health: HealthState,
}

impl BridgeState {
    /// Create a new bridge state
    pub fn new(
        http: reqwest::Client,
        endpoint: String,
        stdout_tx: mpsc::UnboundedSender<String>,
        health: HealthState,
    ) -> Self {
        Self {
            http,
            endpoint,
            connection_id: Mutex::new(None),
            negotiated_version: Mutex::new(None),
            open_sessions: Mutex::new(HashSet::new()),
            stdout_tx,
            health,
        }
    }

    /// Get the connection ID
    ///
    /// # Examples
    ///
    /// ```
    /// # fn main() -> acp_bridge::Result<()> {
    /// # let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    /// # rt.block_on(run())?;
    /// # Ok(())
    /// # }
    /// # async fn run() -> acp_bridge::Result<()> {
    /// use acp_bridge::client::build_state;
    /// use acp_bridge::server::HealthState;
    /// use acp_bridge::tls::TlsConfig;
    /// use tokio::sync::mpsc;
    ///
    /// let (tx, _rx) = mpsc::unbounded_channel();
    /// let state = build_state("http://127.0.0.1:3000", &TlsConfig::default(), tx, HealthState::new())?;
    /// assert_eq!(state.connection_id().await, None);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn connection_id(&self) -> Option<String> {
        self.connection_id.lock().await.clone()
    }

    /// Set the connection ID
    pub(crate) async fn set_connection_id(&self, id: String) {
        *self.connection_id.lock().await = Some(id);
    }

    /// Get the ACP protocol version negotiated in the initialize response
    pub async fn negotiated_version(&self) -> Option<u16> {
        *self.negotiated_version.lock().await
    }

    /// Record the negotiated ACP protocol version
    pub(crate) async fn set_negotiated_version(&self, version: u16) {
        *self.negotiated_version.lock().await = Some(version);
    }

    /// Whether the initialize handshake succeeded (readiness signal)
    pub fn is_ready(&self) -> bool {
        self.health.is_ready()
    }

    /// Check if a session SSE stream is already open, and mark it if not.
    /// Returns true if the session was already open.
    pub(crate) async fn mark_session_open(&self, session_id: &str) -> bool {
        let mut sessions = self.open_sessions.lock().await;
        !sessions.insert(session_id.to_string())
    }
}

/// Returns true if `msg` is a JSON-RPC `initialize` request.
///
/// The method name is `initialize` in both ACP v1 and the v2 draft, so this
/// detection works for clients of either protocol version.
///
/// # Examples
///
/// ```
/// use acp_bridge::bridge::is_initialize_request;
/// use serde_json::json;
///
/// assert!(is_initialize_request(&json!({"id": 1, "method": "initialize"})));
/// assert!(!is_initialize_request(&json!({"id": 1, "method": "session/new"})));
/// ```
pub fn is_initialize_request(msg: &Value) -> bool {
    msg.get("id").is_some() && msg.get("method").and_then(|m| m.as_str()) == Some("initialize")
}

/// Collection of spawned SSE reader tasks, so a transport can abort them when
/// its connection ends.
pub type SseHandles = Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>;

/// Process one client message (a single NDJSON line, or one line of a
/// WebSocket text frame).
///
/// Blank and unparseable lines are logged and skipped; a valid message is
/// routed to the backend (initialize handshake, session stream opening, or
/// plain POST). SSE replies keep flowing to the state's outbound channel
/// after this call returns.
///
/// # Errors
///
/// Returns an error if the initialize handshake fails or a POST to the
/// backend fails. Transports treat that as fatal for the connection.
///
/// # Examples
///
/// ```
/// # fn main() -> acp_bridge::Result<()> {
/// # let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
/// # rt.block_on(run())?;
/// # Ok(())
/// # }
/// # async fn run() -> acp_bridge::Result<()> {
/// use acp_bridge::bridge::process_client_line;
/// use acp_bridge::client::build_state;
/// use acp_bridge::server::HealthState;
/// use acp_bridge::tls::TlsConfig;
/// use tokio::sync::{Mutex, mpsc};
///
/// let (tx, _rx) = mpsc::unbounded_channel();
/// let state = build_state("http://127.0.0.1:3000", &TlsConfig::default(), tx, HealthState::new())?;
/// let handles: acp_bridge::bridge::SseHandles = Default::default();
/// // Blank lines are ignored without touching the network.
/// process_client_line(&state, &handles, "   ").await?;
/// # Ok(())
/// # }
/// ```
pub async fn process_client_line(
    state: &Arc<BridgeState>,
    sse_handles: &SseHandles,
    line: &str,
) -> Result<()> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(());
    }

    debug!(line = %trimmed, "client message");
    metrics::counter!("acp_messages_processed_total").increment(1);

    let msg: Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(e) => {
            warn!(error = %e, raw = %trimmed, "Failed to parse JSON-RPC message from client");
            metrics::counter!("acp_errors_total", "op" => "parse").increment(1);
            return Ok(());
        }
    };

    if is_initialize_request(&msg) {
        backend::handle_initialize(state, trimmed).await?;
        let handle = backend::spawn_sse_stream(state.clone(), None);
        sse_handles.lock().await.push(handle);
        return Ok(());
    }

    let session_id = extract_session_id(&msg);
    if let Some(sid) = &session_id {
        let already_open = state.mark_session_open(sid).await;
        if !already_open {
            debug!(session_id = %sid, "Opening session SSE stream");
            let handle = backend::spawn_sse_stream(state.clone(), Some(sid.clone()));
            sse_handles.lock().await.push(handle);
        }
    }

    backend::post_message(state, trimmed, session_id.as_deref()).await
}

/// Close the backend connection (DELETE) if an initialize handshake had
/// established one. Called when a client transport ends (stdin EOF, WebSocket
/// close).
pub async fn close_connection(state: &Arc<BridgeState>) {
    if let Some(conn_id) = state.connection_id().await {
        debug!(connection_id = %conn_id, "Sending DELETE to close connection");
        backend::delete_connection(state, conn_id).await;
    }
}

/// Abort all SSE reader tasks spawned for a connection.
pub async fn abort_sse_streams(sse_handles: &SseHandles) {
    let handles = sse_handles.lock().await;
    for handle in handles.iter() {
        handle.abort();
    }
}

/// Process NDJSON lines from `reader`, forwarding each to the HTTP endpoint.
///
/// On EOF, sends a DELETE request to close the connection.
///
/// Generic over the reader so tests can feed in-memory input; `main` passes
/// stdin. Works for ACP v1 and v2 clients alike: the framing (one JSON-RPC
/// message per line) and the message surface the bridge inspects (the
/// `initialize` method, `params.sessionId`) are identical in both versions.
///
/// # Errors
///
/// Returns an error on stdin I/O failure, if the initialize handshake fails,
/// or if a POST to the backend fails.
///
/// # Examples
///
/// ```
/// # fn main() -> acp_bridge::Result<()> {
/// # let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
/// # rt.block_on(run())?;
/// # Ok(())
/// # }
/// # async fn run() -> acp_bridge::Result<()> {
/// use acp_bridge::bridge::process_stdin;
/// use acp_bridge::client::build_state;
/// use acp_bridge::server::HealthState;
/// use acp_bridge::tls::TlsConfig;
/// use std::sync::Arc;
/// use tokio::io::BufReader;
/// use tokio::sync::{Mutex, mpsc};
///
/// let (tx, _rx) = mpsc::unbounded_channel();
/// let state = build_state("http://127.0.0.1:3000", &TlsConfig::default(), tx, HealthState::new())?;
/// let handles: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
/// // Empty input reaches EOF immediately; no connection was opened, so no
/// // DELETE is sent and the call succeeds without any network traffic.
/// process_stdin(state, handles, BufReader::new(&b""[..])).await?;
/// # Ok(())
/// # }
/// ```
#[tracing::instrument(name = "bridge.process_stdin", skip_all)]
pub async fn process_stdin<R>(
    state: Arc<BridgeState>,
    sse_handles: SseHandles,
    reader: R,
) -> Result<()>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    let mut lines = reader.lines();

    while let Some(line) = lines.next_line().await? {
        process_client_line(&state, &sse_handles, &line).await?;
    }

    // stdin closed — close the backend connection
    close_connection(&state).await;

    Ok(())
}

#[cfg(test)]
mod tests;
