//! Transparent stdio ↔ WebSocket bridge core.
//!
//! Forwards ACP JSON-RPC messages between a local client speaking
//! newline-delimited JSON on stdin/stdout and a remote ACP server speaking
//! the ACP WebSocket transport: one JSON-RPC message per text frame, binary
//! frames ignored. The bridge is fully transparent — it never inspects,
//! modifies, or reorders messages; the `initialize` handshake and the session
//! lifecycle are end-to-end between the client and the server.

use crate::error::{Error, Result};
use crate::telemetry;
use futures::{Sink, SinkExt, Stream, StreamExt};
use std::future::Future;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio_tungstenite::tungstenite::Message;
use tracing::{Instrument, debug, info_span, warn};

/// Run the bridge: forward NDJSON lines from `reader` to the WebSocket `ws`
/// as text frames, and text frames from `ws` to `writer` as NDJSON lines.
///
/// The loop ends when stdin reaches EOF, the server closes the connection,
/// the `shutdown` future resolves (SIGTERM/SIGINT in `main`), or an error
/// occurs. On stdin EOF and on shutdown, a WebSocket close frame is sent
/// before returning.
///
/// Generic over the stdio halves, the WebSocket stream, and the shutdown
/// future so tests can drive it with in-memory fakes; `main` passes stdin,
/// stdout, the connected client socket, and a signal future.
///
/// # Errors
///
/// Returns an error on stdin/stdout I/O failure or a WebSocket protocol
/// error. Blank lines are skipped; lines that do not parse as JSON are still
/// forwarded (the bridge is transparent) but logged and counted as errors.
///
/// # Examples
///
/// ```no_run
/// use acp_bridge::bridge;
/// use tokio::io::BufReader;
/// use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
///
/// # async fn run(ws: WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>) -> acp_bridge::Result<()> {
/// bridge::run(
///     BufReader::new(tokio::io::stdin()),
///     tokio::io::stdout(),
///     ws,
///     std::future::pending(), // no signal handling in this example
/// )
/// .await
/// # }
/// ```
pub async fn run<R, W, S, E, F>(reader: R, mut writer: W, ws: S, shutdown: F) -> Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
    S: Stream<Item = std::result::Result<Message, E>> + Sink<Message, Error = E> + Unpin,
    Error: From<E>,
    F: Future<Output = ()>,
{
    let mut lines = reader.lines();
    let mut ws = ws;
    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            _ = &mut shutdown => {
                debug!("shutdown signal — closing the WebSocket connection");
                let _ = ws.send(Message::Close(None)).await;
                return Ok(());
            }
            line = lines.next_line() => {
                let line = match line {
                    Ok(Some(line)) => line,
                    Ok(None) => {
                        debug!("stdin EOF — closing the WebSocket connection");
                        let _ = ws.send(Message::Close(None)).await;
                        return Ok(());
                    }
                    Err(e) => {
                        telemetry::count_error();
                        return Err(e.into());
                    }
                };
                if let Err(e) = forward_to_server(&mut ws, &line).await {
                    telemetry::count_error();
                    return Err(e);
                }
            }
            frame = ws.next() => {
                let Some(frame) = frame else {
                    debug!("WebSocket stream ended");
                    return Ok(());
                };
                match frame {
                    Ok(Message::Text(text)) => {
                        if let Err(e) = forward_to_client(&mut writer, &text).await {
                            telemetry::count_error();
                            return Err(e);
                        }
                    }
                    // The ACP WebSocket transport ignores binary frames.
                    Ok(Message::Binary(_)) => debug!("ignoring binary frame"),
                    // tungstenite answers Ping frames with Pong automatically.
                    Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) => {}
                    Ok(Message::Close(frame)) => {
                        debug!(?frame, "server closed the WebSocket connection");
                        return Ok(());
                    }
                    Err(e) => {
                        telemetry::count_error();
                        return Err(e.into());
                    }
                }
            }
        }
    }
}

/// Forward one stdin line to the server as a single text frame.
async fn forward_to_server<S, E>(ws: &mut S, line: &str) -> Result<()>
where
    S: Sink<Message, Error = E> + Unpin,
    Error: From<E>,
{
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(());
    }

    let method = message_method(trimmed);
    let span = info_span!(
        "bridge.to_server",
        method = method.as_deref().unwrap_or("unknown")
    );
    async {
        debug!(line = %trimmed, "client message");
        if method.is_none() {
            // Transparent: forward anyway, but make the anomaly visible.
            warn!(line = %trimmed, "forwarding a message that is not valid JSON-RPC");
            telemetry::count_error();
        }
        ws.send(Message::Text(trimmed.to_owned().into())).await?;
        telemetry::count_to_server();
        Ok(())
    }
    .instrument(span)
    .await
}

/// Forward one server text frame to the client as a single NDJSON line.
async fn forward_to_client<W: AsyncWrite + Unpin>(writer: &mut W, text: &str) -> Result<()> {
    let method = message_method(text);
    let span = info_span!(
        "bridge.to_client",
        method = method.as_deref().unwrap_or("unknown")
    );
    async {
        debug!(line = %text, "server message");
        writer.write_all(text.as_bytes()).await?;
        if !text.ends_with('\n') {
            writer.write_all(b"\n").await?;
        }
        writer.flush().await?;
        telemetry::count_to_client();
        Ok(())
    }
    .instrument(span)
    .await
}

/// Extract the JSON-RPC `method` of a message for observability, if present.
///
/// Responses and notifications without a `method`, and unparseable payloads,
/// yield `None` — the bridge forwards them regardless.
fn message_method(line: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    value.get("method")?.as_str().map(str::to_owned)
}

#[cfg(test)]
mod tests;
