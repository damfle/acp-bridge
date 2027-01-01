//! Shared helpers for the integration tests.
//!
//! Each `tests/*.rs` file is its own crate; everything in this module is
//! used by both of them.

use futures::{SinkExt, StreamExt};
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;

pub const TIMEOUT: Duration = Duration::from_secs(10);

pub const INITIALIZE: &str =
    "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1}}";

/// Start a WebSocket echo server on 127.0.0.1:0.
///
/// `handshake` upgrades each accepted TCP stream to the transport the server
/// speaks (identity for `ws://`, TLS for `wss://`); `None` drops the
/// connection. Every text frame received is recorded on the returned channel
/// and echoed back verbatim.
pub fn spawn_echo_server<F, Fut, S>(
    listener: TcpListener,
    handshake: F,
) -> (SocketAddr, mpsc::UnboundedReceiver<String>)
where
    F: Fn(TcpStream) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Option<S>> + Send,
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let addr = listener.local_addr().expect("listener addr");
    let (tx, rx) = mpsc::unbounded_channel();
    let handshake = Arc::new(handshake);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let tx = tx.clone();
            let handshake = handshake.clone();
            tokio::spawn(async move {
                let Some(stream) = handshake(stream).await else {
                    return;
                };
                echo_loop(stream, tx).await;
            });
        }
    });
    (addr, rx)
}

async fn echo_loop<S>(stream: S, tx: mpsc::UnboundedSender<String>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let Ok(mut ws) = accept_async(stream).await else {
        return;
    };
    while let Some(Ok(msg)) = ws.next().await {
        match msg {
            Message::Text(text) => {
                let _ = tx.send(text.to_string());
                if ws.send(Message::Text(text)).await.is_err() {
                    break;
                }
            }
            Message::Close(_) => {
                let _ = ws.close(None).await;
                break;
            }
            _ => {}
        }
    }
}
