//! End-to-end tests for the stdio ↔ WebSocket bridge.
//!
//! A real WebSocket echo server (`ws://`, and `wss://` with a throwaway
//! rcgen PKI) plays the ACP server; in-memory pipes play the ACP client's
//! stdio. One test drives the actual `acp-bridge` binary as a subprocess.

use acp_bridge::bridge;
use acp_bridge::tls::{TlsConfig, client_config};
use futures::{SinkExt, StreamExt};
use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{Connector, accept_async, connect_async, connect_async_tls_with_config};

const TIMEOUT: Duration = Duration::from_secs(10);

const INITIALIZE: &str =
    "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1}}";

/// Start a WebSocket echo server on 127.0.0.1:0.
///
/// `handshake` upgrades each accepted TCP stream to the transport the server
/// speaks (identity for `ws://`, TLS for `wss://`); `None` drops the
/// connection. Every text frame received is recorded on the returned channel
/// and echoed back verbatim.
fn spawn_echo_server<F, Fut, S>(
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

/// Drive the bridge against `ws`: send `INITIALIZE` on the client's stdin,
/// assert the server received it verbatim and its echo came back on stdout,
/// then close stdin and assert a clean exit.
async fn round_trip<C>(
    ws: tokio_tungstenite::WebSocketStream<C>,
    seen: &mut mpsc::UnboundedReceiver<String>,
) where
    C: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (client_writer, bridge_reader) = tokio::io::duplex(1024);
    let (bridge_writer, client_reader) = tokio::io::duplex(1024);
    let task = tokio::spawn(bridge::run(
        BufReader::new(bridge_reader),
        bridge_writer,
        ws,
        std::future::pending(),
    ));

    let mut client_writer = client_writer;
    client_writer
        .write_all(format!("{INITIALIZE}\n").as_bytes())
        .await
        .expect("write stdin");

    // The server received the exact line as one text frame...
    let received = tokio::time::timeout(TIMEOUT, seen.recv())
        .await
        .expect("server saw nothing")
        .expect("server channel closed");
    assert_eq!(received, INITIALIZE);

    // ...and its echo comes back to the client as one NDJSON line.
    let mut lines = BufReader::new(client_reader).lines();
    let line = tokio::time::timeout(TIMEOUT, lines.next_line())
        .await
        .expect("no echo on stdout")
        .expect("stdout I/O error")
        .expect("stdout EOF");
    assert_eq!(line, INITIALIZE);

    // stdin EOF: the bridge closes the WebSocket and exits cleanly.
    drop(client_writer);
    tokio::time::timeout(TIMEOUT, task)
        .await
        .expect("bridge did not exit on stdin EOF")
        .expect("bridge task panicked")
        .expect("bridge returned an error");
}

#[tokio::test(flavor = "multi_thread")]
async fn stdio_ws_round_trip() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind");
    let (addr, mut seen) = spawn_echo_server(listener, |stream| async move { Some(stream) });
    let (ws, _resp) = connect_async(format!("ws://{addr}/acp"))
        .await
        .expect("ws connect");
    round_trip(ws, &mut seen).await;
}

/// A throwaway PKI for `wss://`: one CA plus one server certificate with an
/// IP SAN for 127.0.0.1, written as PEM files.
struct TestPki {
    dir: PathBuf,
}

impl TestPki {
    fn generate(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("acp-wss-it-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let ca_key = KeyPair::generate().unwrap();
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();
        let issuer = rcgen::Issuer::from_params(&ca_params, &ca_key);

        let mut srv_params = CertificateParams::new(vec![Ipv4Addr::LOCALHOST.to_string()]).unwrap();
        srv_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        let srv_key = KeyPair::generate().unwrap();
        let srv_cert = srv_params.signed_by(&srv_key, &issuer).unwrap();

        std::fs::write(dir.join("ca.pem"), ca_cert.pem()).unwrap();
        std::fs::write(dir.join("server.pem"), srv_cert.pem()).unwrap();
        std::fs::write(dir.join("server-key.pem"), srv_key.serialize_pem()).unwrap();

        Self { dir }
    }

    fn ca_bundle(&self) -> PathBuf {
        self.dir.join("ca.pem")
    }

    /// rustls server config presenting the server certificate.
    fn server_config(&self) -> Arc<rustls::ServerConfig> {
        let cert_pem = std::fs::read(self.dir.join("server.pem")).unwrap();
        let certs = rustls_pemfile::certs(&mut std::io::BufReader::new(cert_pem.as_slice()))
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let key_pem = std::fs::read(self.dir.join("server-key.pem")).unwrap();
        let key = rustls_pemfile::private_key(&mut std::io::BufReader::new(key_pem.as_slice()))
            .unwrap()
            .unwrap();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .unwrap();
        Arc::new(config)
    }

    /// Start a `wss://` echo server with this PKI; returns its address and
    /// the received-frames channel.
    async fn spawn_wss_echo_server(&self) -> (SocketAddr, mpsc::UnboundedReceiver<String>) {
        let acceptor = tokio_rustls::TlsAcceptor::from(self.server_config());
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind");
        spawn_echo_server(listener, move |stream| {
            let acceptor = acceptor.clone();
            async move { acceptor.accept(stream).await.ok() }
        })
    }
}

impl Drop for TestPki {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn stdio_wss_round_trip_with_private_ca() {
    let pki = TestPki::generate("ok");
    let (addr, mut seen) = pki.spawn_wss_echo_server().await;

    let tls = TlsConfig {
        ca_cert: Some(pki.ca_bundle()),
    };
    let connector = Connector::Rustls(client_config(&tls).expect("client config"));
    let (ws, _resp) =
        connect_async_tls_with_config(format!("wss://{addr}/acp"), None, false, Some(connector))
            .await
            .expect("wss connect");
    round_trip(ws, &mut seen).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn wss_fails_without_the_private_ca() {
    let pki = TestPki::generate("no-ca");
    let (addr, _seen) = pki.spawn_wss_echo_server().await;

    // webpki roots only: the throwaway CA is unknown, so the handshake must
    // fail during the connection attempt.
    let connector = Connector::Rustls(client_config(&TlsConfig::default()).expect("client config"));
    let result =
        connect_async_tls_with_config(format!("wss://{addr}/acp"), None, false, Some(connector))
            .await;
    assert!(
        result.is_err(),
        "handshake must fail without the private CA"
    );
}

/// The real binary, driven as a subprocess: NDJSON in on stdin, echo back out
/// on stdout, clean exit on stdin EOF.
#[tokio::test(flavor = "multi_thread")]
async fn binary_forwards_stdio_to_websocket() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind");
    let (addr, mut seen) = spawn_echo_server(listener, |stream| async move { Some(stream) });

    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_acp-bridge"))
        .arg("--url")
        .arg(format!("ws://{addr}/acp"))
        .arg("--log-file")
        .arg("stderr")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn acp-bridge");

    let mut stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");

    stdin
        .write_all(format!("{INITIALIZE}\n").as_bytes())
        .await
        .expect("write to bridge stdin");

    let received = tokio::time::timeout(TIMEOUT, seen.recv())
        .await
        .expect("server saw nothing")
        .expect("server channel closed");
    assert_eq!(received, INITIALIZE);

    let mut lines = BufReader::new(stdout).lines();
    let line = tokio::time::timeout(TIMEOUT, lines.next_line())
        .await
        .expect("no echo on the binary's stdout")
        .expect("stdout I/O error")
        .expect("stdout EOF");
    assert_eq!(line, INITIALIZE);

    // stdin EOF must end the process with a success status.
    drop(stdin);
    let status = tokio::time::timeout(TIMEOUT, child.wait())
        .await
        .expect("binary did not exit on stdin EOF")
        .expect("wait failed");
    assert!(status.success(), "expected a clean exit, got {status}");
}
