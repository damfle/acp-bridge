//! WebSocket bridge transport: serves the ACP bridge as a WebSocket server
//! (`ws://`, or `wss://` when a server certificate is configured).
//!
//! Each accepted WebSocket connection is an independent bridge session,
//! equivalent to one stdio run: the client sends one JSON-RPC message per
//! text frame (frames may contain several newline-separated messages), the
//! connection drives its own `initialize` handshake, SSE streams, and DELETE
//! teardown against the ACP HTTP/SSE backend. This makes the bridge
//! usable by remote clients — browsers, web front-ends, or agents on other
//! hosts — where stdio is not an option, with TLS providing transport
//! security.

use crate::bridge::{SseHandles, abort_sse_streams, close_connection, process_client_line};
use crate::client::build_state;
use crate::config::WsConfig;
use crate::error::{Error, Result};
use crate::server::HealthState;
use crate::tls::TlsConfig;
use futures::{SinkExt, StreamExt};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, error, info, warn};

/// A client-facing stream: plain TCP, or TLS-wrapped for `wss://`
///
/// Implements the async IO traits so `accept_async` can drive the WebSocket
/// handshake over either variant.
enum MaybeSecure {
    /// Plain TCP connection (ws://)
    Plain(TcpStream),
    /// TLS session accepted with the configured server certificate (wss://)
    Tls(Box<tokio_rustls::server::TlsStream<TcpStream>>),
}

impl AsyncRead for MaybeSecure {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.as_mut().get_mut() {
            MaybeSecure::Plain(s) => Pin::new(s).poll_read(cx, buf),
            MaybeSecure::Tls(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for MaybeSecure {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.as_mut().get_mut() {
            MaybeSecure::Plain(s) => Pin::new(s).poll_write(cx, buf),
            MaybeSecure::Tls(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.as_mut().get_mut() {
            MaybeSecure::Plain(s) => Pin::new(s).poll_flush(cx),
            MaybeSecure::Tls(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.as_mut().get_mut() {
            MaybeSecure::Plain(s) => Pin::new(s).poll_shutdown(cx),
            MaybeSecure::Tls(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

/// Run the WebSocket bridge server on an already-bound listener until the
/// listener fails.
///
/// Every accepted connection is handled in its own task with its own
/// [`crate::bridge::BridgeState`]; connections are independent and do not
/// share ACP sessions. The readiness flag in `health` flips once any
/// connection completes the `initialize` handshake.
///
/// # Errors
///
/// Returns an error if accepting a connection fails.
///
/// # Examples
///
/// ```no_run
/// # fn main() -> acp_bridge::Result<()> {
/// # let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
/// # rt.block_on(run())?;
/// # Ok(())
/// # }
/// # async fn run() -> acp_bridge::Result<()> {
/// use acp_bridge::config::WsConfig;
/// use acp_bridge::server::HealthState;
/// use acp_bridge::tls::TlsConfig;
/// use acp_bridge::ws::run_ws_server;
/// use tokio::net::TcpListener;
///
/// let listener = TcpListener::bind("127.0.0.1:8080").await?;
/// let cfg = WsConfig { listen: "127.0.0.1:8080".to_string(), tls: None };
/// run_ws_server(
///     listener,
///     cfg,
///     "http://127.0.0.1:3000".to_string(),
///     TlsConfig::default(),
///     HealthState::new(),
/// )
/// .await
/// # }
/// ```
pub async fn run_ws_server(
    listener: TcpListener,
    ws_cfg: WsConfig,
    backend_url: String,
    backend_tls: TlsConfig,
    health: HealthState,
) -> Result<()> {
    info!(
        addr = %listener.local_addr()?,
        tls = ws_cfg.tls.is_some(),
        "WebSocket bridge listening"
    );

    let acceptor = match &ws_cfg.tls {
        Some(tls) => Some(tokio_rustls::TlsAcceptor::from(tls.load()?)),
        None => None,
    };
    let server = Arc::new(WsServer {
        backend_url,
        backend_tls,
        acceptor,
        health,
    });

    loop {
        let (socket, peer) = match listener.accept().await {
            Ok(pair) => pair,
            Err(e) => {
                error!(error = %e, "WebSocket accept failed");
                return Err(e.into());
            }
        };

        let server = server.clone();

        tokio::spawn(async move {
            metrics::gauge!("acp_ws_connections").increment(1.0);
            if let Err(e) = handle_connection(socket, peer, server).await {
                debug!(peer = %peer, error = %e, "WebSocket connection ended with error");
                metrics::counter!("acp_errors_total", "op" => "ws").increment(1);
            }
            metrics::gauge!("acp_ws_connections").decrement(1.0);
        });
    }
}

/// Immutable per-server context shared by all connection tasks
struct WsServer {
    /// URL of the ACP HTTP/SSE backend
    backend_url: String,
    /// TLS settings for the backend connection
    backend_tls: TlsConfig,
    /// TLS acceptor for `wss://`; None means plain `ws://`
    acceptor: Option<tokio_rustls::TlsAcceptor>,
    /// Shared health state
    health: HealthState,
}

/// Drive one WebSocket client connection through the bridge pipeline.
#[tracing::instrument(name = "ws.connection", skip_all, fields(peer = %peer))]
async fn handle_connection(
    socket: TcpStream,
    peer: SocketAddr,
    server: Arc<WsServer>,
) -> Result<()> {
    let secure = match &server.acceptor {
        Some(acc) => MaybeSecure::Tls(Box::new(acc.accept(socket).await.map_err(|e| {
            Error::WsTlsServerConfigInvalid {
                reason: format!("TLS handshake with {peer} failed: {e}"),
            }
        })?)),
        None => MaybeSecure::Plain(socket),
    };

    let mut ws = match accept_async(secure).await {
        Ok(ws) => ws,
        Err(e) => {
            metrics::counter!("acp_errors_total", "op" => "ws_handshake").increment(1);
            return Err(e.into());
        }
    };
    debug!(peer = %peer, "WebSocket client connected");

    let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let state = build_state(
        &server.backend_url,
        &server.backend_tls,
        out_tx,
        server.health.clone(),
    )?;
    let sse_handles: SseHandles = Arc::new(Mutex::new(Vec::new()));

    // Read client frames and write backend messages until either side ends.
    let outcome = loop {
        tokio::select! {
            biased;
            Some(line) = out_rx.recv() => {
                if let Err(e) = ws.send(Message::Text(line.into())).await {
                    break Err(e.into());
                }
            }
            msg = ws.next() => {
                match msg {
                    None => break Ok(()),
                    Some(Err(e)) => break Err(e.into()),
                    Some(Ok(Message::Text(text))) => {
                        if let Err(e) = process_frame(&state, &sse_handles, text.as_str()).await {
                            break Err(e);
                        }
                    }
                    Some(Ok(Message::Binary(data))) => {
                        match std::str::from_utf8(&data) {
                            Ok(text) => {
                                if let Err(e) = process_frame(&state, &sse_handles, text).await {
                                    break Err(e);
                                }
                            }
                            Err(_) => {
                                warn!(peer = %peer, "Ignoring binary frame with invalid UTF-8");
                                metrics::counter!("acp_errors_total", "op" => "parse").increment(1);
                            }
                        }
                    }
                    // tungstenite answers Ping frames with Pong automatically.
                    Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
                    Some(Ok(Message::Close(frame))) => {
                        debug!(peer = %peer, frame = ?frame, "WebSocket client closed");
                        break Ok(());
                    }
                }
            }
        }
    };

    // Teardown: stop SSE readers, close the backend connection (DELETE),
    // and politely close the WebSocket.
    abort_sse_streams(&sse_handles).await;
    close_connection(&state).await;
    let _ = ws.close(None).await;

    outcome
}

/// Process one WebSocket frame: every line of the payload is a JSON-RPC
/// message (a frame normally holds exactly one, but NDJSON-style frames with
/// several lines are accepted as well).
async fn process_frame(
    state: &Arc<crate::bridge::BridgeState>,
    sse_handles: &SseHandles,
    frame: &str,
) -> Result<()> {
    for line in frame.lines() {
        process_client_line(state, sse_handles, line).await?;
    }
    Ok(())
}
