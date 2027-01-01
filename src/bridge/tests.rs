//! Unit tests for the bridge core, driven with in-memory fakes.

use super::{message_method, run};
use crate::error::Error;
use futures::channel::mpsc;
use futures::task::{Context, Poll};
use futures::{Sink, Stream, StreamExt};
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio_tungstenite::tungstenite::Message;

const TIMEOUT: Duration = Duration::from_secs(5);

/// In-memory WebSocket fake: `to_bridge` yields the frames the "server"
/// sends, `from_bridge` collects the frames the bridge sends.
struct FakeWs {
    to_bridge: mpsc::UnboundedReceiver<std::result::Result<Message, std::io::Error>>,
    from_bridge: mpsc::UnboundedSender<Message>,
}

type ServerTx = mpsc::UnboundedSender<std::result::Result<Message, std::io::Error>>;
type BridgeRx = mpsc::UnboundedReceiver<Message>;

impl FakeWs {
    fn pair() -> (FakeWs, ServerTx, BridgeRx) {
        let (to_bridge_tx, to_bridge_rx) = mpsc::unbounded();
        let (from_bridge_tx, from_bridge_rx) = mpsc::unbounded();
        (
            FakeWs {
                to_bridge: to_bridge_rx,
                from_bridge: from_bridge_tx,
            },
            to_bridge_tx,
            from_bridge_rx,
        )
    }
}

impl Stream for FakeWs {
    type Item = std::result::Result<Message, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.to_bridge).poll_next(cx)
    }
}

impl Sink<Message> for FakeWs {
    type Error = std::io::Error;

    fn poll_ready(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::result::Result<(), Self::Error>> {
        Pin::new(&mut self.from_bridge)
            .poll_ready(cx)
            .map_err(|e| std::io::Error::other(e.to_string()))
    }

    fn start_send(mut self: Pin<&mut Self>, item: Message) -> std::result::Result<(), Self::Error> {
        Pin::new(&mut self.from_bridge)
            .start_send(item)
            .map_err(|e| std::io::Error::other(e.to_string()))
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::result::Result<(), Self::Error>> {
        Pin::new(&mut self.from_bridge)
            .poll_flush(cx)
            .map_err(|e| std::io::Error::other(e.to_string()))
    }

    fn poll_close(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::result::Result<(), Self::Error>> {
        Pin::new(&mut self.from_bridge)
            .poll_close(cx)
            .map_err(|e| std::io::Error::other(e.to_string()))
    }
}

/// A running bridge plus the client-side ends of its stdio pipes.
struct Harness {
    task: tokio::task::JoinHandle<crate::Result<()>>,
    client_writer: tokio::io::DuplexStream,
    client_lines: Lines<BufReader<tokio::io::DuplexStream>>,
    server_tx: ServerTx,
    bridge_rx: BridgeRx,
}

fn spawn_bridge(shutdown: impl Future<Output = ()> + Send + 'static) -> Harness {
    let (ws, server_tx, bridge_rx) = FakeWs::pair();
    let (client_writer, bridge_reader) = tokio::io::duplex(1024);
    let (bridge_writer, client_reader) = tokio::io::duplex(1024);
    let task = tokio::spawn(run(
        BufReader::new(bridge_reader),
        bridge_writer,
        ws,
        shutdown,
    ));
    Harness {
        task,
        client_writer,
        client_lines: BufReader::new(client_reader).lines(),
        server_tx,
        bridge_rx,
    }
}

async fn next_frame(rx: &mut BridgeRx) -> Message {
    tokio::time::timeout(TIMEOUT, rx.next())
        .await
        .expect("frame timeout")
        .expect("bridge dropped the frame channel")
}

async fn next_line(lines: &mut Lines<BufReader<tokio::io::DuplexStream>>) -> String {
    tokio::time::timeout(TIMEOUT, lines.next_line())
        .await
        .expect("line timeout")
        .expect("stdout I/O error")
        .expect("stdout reached EOF")
}

#[tokio::test]
async fn forwards_messages_both_ways() {
    let mut h = spawn_bridge(std::future::pending());

    h.client_writer
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}\n")
        .await
        .unwrap();
    match next_frame(&mut h.bridge_rx).await {
        Message::Text(t) => {
            assert_eq!(
                t.as_str(),
                "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}"
            )
        }
        other => panic!("expected a text frame, got {other:?}"),
    }

    h.server_tx
        .unbounded_send(Ok(Message::Text(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}".into(),
        )))
        .unwrap();
    assert_eq!(
        next_line(&mut h.client_lines).await,
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}"
    );

    // stdin EOF: the bridge closes the WebSocket and exits cleanly.
    drop(h.client_writer);
    tokio::time::timeout(TIMEOUT, h.task)
        .await
        .expect("bridge did not exit on stdin EOF")
        .unwrap()
        .unwrap();
    assert!(matches!(
        next_frame(&mut h.bridge_rx).await,
        Message::Close(_)
    ));
}

#[tokio::test]
async fn blank_lines_are_skipped() {
    let mut h = spawn_bridge(std::future::pending());

    h.client_writer.write_all(b"\n   \n\t\n").await.unwrap();
    h.client_writer
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"session/new\"}\n")
        .await
        .unwrap();

    // Exactly one frame arrives: the blank lines produced nothing.
    match next_frame(&mut h.bridge_rx).await {
        Message::Text(t) => {
            assert_eq!(
                t.as_str(),
                "{\"jsonrpc\":\"2.0\",\"method\":\"session/new\"}"
            )
        }
        other => panic!("expected a text frame, got {other:?}"),
    }
    drop(h.client_writer);
    tokio::time::timeout(TIMEOUT, h.task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn unparseable_lines_are_still_forwarded() {
    let mut h = spawn_bridge(std::future::pending());

    h.client_writer
        .write_all(b"this is not json\n")
        .await
        .unwrap();
    match next_frame(&mut h.bridge_rx).await {
        Message::Text(t) => assert_eq!(t.as_str(), "this is not json"),
        other => panic!("expected a text frame, got {other:?}"),
    }
    drop(h.client_writer);
    tokio::time::timeout(TIMEOUT, h.task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn binary_frames_are_ignored() {
    let mut h = spawn_bridge(std::future::pending());

    h.server_tx
        .unbounded_send(Ok(Message::Binary(vec![0xde, 0xad].into())))
        .unwrap();
    h.server_tx
        .unbounded_send(Ok(Message::Text(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}".into(),
        )))
        .unwrap();

    // Only the text frame reaches stdout; the binary frame produced nothing.
    assert_eq!(
        next_line(&mut h.client_lines).await,
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}"
    );
    drop(h.client_writer);
    tokio::time::timeout(TIMEOUT, h.task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn server_close_frame_ends_the_bridge() {
    let h = spawn_bridge(std::future::pending());

    h.server_tx
        .unbounded_send(Ok(Message::Close(None)))
        .unwrap();
    tokio::time::timeout(TIMEOUT, h.task)
        .await
        .expect("bridge did not exit on server close")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn ended_stream_ends_the_bridge() {
    let h = spawn_bridge(std::future::pending());

    // The server hangs up without a close frame: the stream yields None.
    drop(h.server_tx);
    tokio::time::timeout(TIMEOUT, h.task)
        .await
        .expect("bridge did not exit on stream end")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn websocket_errors_are_returned() {
    let h = spawn_bridge(std::future::pending());

    h.server_tx
        .unbounded_send(Err(std::io::Error::other("boom")))
        .unwrap();
    let result = tokio::time::timeout(TIMEOUT, h.task)
        .await
        .expect("bridge did not exit on websocket error")
        .unwrap();
    assert!(matches!(result, Err(Error::Io(_))));
}

#[tokio::test]
async fn stdout_failures_are_returned() {
    let h = spawn_bridge(std::future::pending());

    // Closing the read end of the stdout pipe makes the next write fail.
    drop(h.client_lines);
    h.server_tx
        .unbounded_send(Ok(Message::Text(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}".into(),
        )))
        .unwrap();
    let result = tokio::time::timeout(TIMEOUT, h.task)
        .await
        .expect("bridge did not exit on stdout failure")
        .unwrap();
    assert!(matches!(result, Err(Error::Io(_))));
}

#[tokio::test]
async fn shutdown_signal_closes_the_websocket() {
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let mut h = spawn_bridge(async move {
        let _ = rx.await;
    });

    tx.send(()).unwrap();
    tokio::time::timeout(TIMEOUT, h.task)
        .await
        .expect("bridge did not exit on shutdown")
        .unwrap()
        .unwrap();
    assert!(matches!(
        next_frame(&mut h.bridge_rx).await,
        Message::Close(_)
    ));
}

#[test]
fn message_method_extraction() {
    assert_eq!(
        message_method("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}"),
        Some("initialize".to_string())
    );
    // Responses carry no method.
    assert_eq!(
        message_method("{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}"),
        None
    );
    // Unparseable payloads yield None but are still forwarded by the caller.
    assert_eq!(message_method("not json"), None);
}
