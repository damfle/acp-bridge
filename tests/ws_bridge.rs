//! End-to-end tests for the WebSocket bridge transport: an ACP client
//! connects over `ws://` (and `wss://` with TLS) and drives the same
//! initialize → POST → SSE → DELETE flow as the stdio bridge.
//!
//! A mock ACP HTTP/SSE backend (same wire contract as `acp_versions.rs`)
//! records every request the bridge makes.

use acp_bridge::config::WsConfig;
use acp_bridge::server::HealthState;
use acp_bridge::tls::{TlsConfig, WsTlsConfig};
use acp_bridge::ws::run_ws_server;
use futures::{SinkExt, StreamExt};
use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{client_async, connect_async};

const TIMEOUT: Duration = Duration::from_secs(10);

/// One HTTP request received by the mock backend.
#[derive(Debug, Clone)]
struct Recorded {
    method: String,
    headers: HashMap<String, String>,
    body: String,
}

impl Recorded {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

/// Start the mock ACP HTTP/SSE backend; returns its address and a receiver
/// of every request it served.
async fn start_mock_backend() -> (String, mpsc::UnboundedReceiver<Recorded>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("mock bind");
    let addr = listener.local_addr().expect("mock addr").to_string();
    let (tx, rx) = mpsc::unbounded_channel::<Recorded>();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let tx = tx.clone();
            tokio::spawn(async move { handle_backend_conn(socket, tx).await });
        }
    });
    (addr, rx)
}

/// Handle one backend HTTP connection: read a single request, record it,
/// respond with the canned ACP reply for its method, close.
async fn handle_backend_conn(mut socket: TcpStream, tx: mpsc::UnboundedSender<Recorded>) {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            }
        }
    };

    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_lowercase(), value.trim().to_string());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
        }
    }
    body.truncate(content_length);
    let body_str = String::from_utf8_lossy(&body).into_owned();

    let session_id = headers.get("acp-session-id").cloned();
    let _ = tx.send(Recorded {
        method: method.clone(),
        headers: headers.clone(),
        body: body_str.clone(),
    });

    if method == "GET" {
        let _ = socket
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
            )
            .await;
        // One SSE event tagged with its scope, then close the stream.
        let event = match session_id.as_deref() {
            Some(sid) => format!(
                "data: {{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{{\"sessionId\":\"{sid}\",\"marker\":\"sse-{sid}\"}}}}\n\n"
            ),
            None => "data: {\"jsonrpc\":\"2.0\",\"method\":\"$/updated\",\"params\":{\"scope\":\"connection\"}}\n\n".to_string(),
        };
        let _ = socket.write_all(event.as_bytes()).await;
        let _ = socket.shutdown().await;
        return;
    }

    if method == "DELETE" {
        let _ = socket
            .write_all(b"HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
            .await;
        return;
    }

    // POST
    let is_initialize =
        !headers.contains_key("acp-connection-id") && body_str.contains("\"initialize\"");
    if is_initialize {
        let parsed = serde_json::from_str::<Value>(&body_str).unwrap_or(Value::Null);
        let id = parsed.get("id").cloned().unwrap_or(Value::from(1));
        let resp_body = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"protocolVersion\":1,\"agentCapabilities\":{{}},\"authMethods\":[]}}}}"
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nacp-connection-id: conn-ws\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{resp_body}",
            resp_body.len()
        );
        let _ = socket.write_all(resp.as_bytes()).await;
    } else {
        let _ = socket
            .write_all(b"HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
            .await;
    }
}

/// Start the WebSocket bridge against the mock backend; returns the address
/// the bridge listens on.
async fn start_ws_bridge(backend_addr: &str, ws_tls: Option<WsTlsConfig>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("ws bind");
    let addr = listener.local_addr().expect("ws addr");
    let cfg = WsConfig {
        listen: addr.to_string(),
        tls: ws_tls,
    };
    tokio::spawn(run_ws_server(
        listener,
        cfg,
        format!("http://{backend_addr}"),
        TlsConfig::default(),
        HealthState::new(),
    ));
    addr
}

/// Throwaway PKI for `wss://`: CA + server certificate (IP SAN 127.0.0.1),
/// written as PEM files; paths resolve via `tls()`, the CA PEM is inline.
struct ServerPki {
    dir: PathBuf,
    ca_cert_pem: String,
}

impl ServerPki {
    fn generate(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("acp-ws-it-{tag}-{}", std::process::id()));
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

        std::fs::write(dir.join("server.pem"), srv_cert.pem()).unwrap();
        std::fs::write(dir.join("server-key.pem"), srv_key.serialize_pem()).unwrap();

        Self {
            dir,
            ca_cert_pem: ca_cert.pem(),
        }
    }

    fn tls(&self) -> WsTlsConfig {
        WsTlsConfig {
            cert: self.dir.join("server.pem"),
            key: self.dir.join("server-key.pem"),
        }
    }
}

impl Drop for ServerPki {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

/// Connect a `wss://` client that trusts `pki`'s CA: TLS via tokio-rustls,
/// then the WebSocket handshake over the secured stream.
async fn connect_wss(
    addr: SocketAddr,
    pki: &ServerPki,
) -> tokio_tungstenite::WebSocketStream<tokio_rustls::client::TlsStream<TcpStream>> {
    let mut roots = rustls::RootCertStore::empty();
    let mut ca = std::io::Cursor::new(pki.ca_cert_pem.as_bytes());
    for cert in rustls_pemfile::certs(&mut ca) {
        roots.add(cert.expect("valid CA pem")).expect("add root");
    }
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let client_config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("aws-lc-rs supports the default TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(client_config));
    let tcp = TcpStream::connect(addr).await.expect("wss tcp");
    let domain = rustls::pki_types::ServerName::from(Ipv4Addr::LOCALHOST);
    let tls = connector.connect(domain, tcp).await.expect("wss tls");
    let (ws, _resp) = client_async(format!("ws://{addr}/acp"), tls)
        .await
        .expect("wss handshake");
    ws
}

async fn recv_bounded<T>(rx: &mut mpsc::UnboundedReceiver<T>) -> Option<T> {
    tokio::time::timeout(TIMEOUT, rx.recv())
        .await
        .ok()
        .flatten()
}

/// Read the next text frame as parsed JSON.
async fn next_json<C>(ws: &mut tokio_tungstenite::WebSocketStream<C>) -> Value
where
    C: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    loop {
        let msg = tokio::time::timeout(TIMEOUT, ws.next())
            .await
            .expect("frame timeout")
            .expect("websocket error")
            .expect("frame");
        match msg {
            Message::Text(t) => return serde_json::from_str(t.as_str()).expect("frame is JSON"),
            Message::Close(_) => panic!("unexpected close from bridge"),
            _ => continue,
        }
    }
}

async fn send_json<C>(ws: &mut tokio_tungstenite::WebSocketStream<C>, msg: Value)
where
    C: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    ws.send(Message::Text(msg.to_string().into()))
        .await
        .expect("send frame");
}

/// Drive a full ACP session over one WebSocket connection and assert every
/// stage: initialize handshake, connection SSE, session SSE, DELETE teardown.
async fn session_flow<C>(
    mut ws: tokio_tungstenite::WebSocketStream<C>,
    requests: &mut mpsc::UnboundedReceiver<Recorded>,
) where
    C: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    send_json(
        &mut ws,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}),
    )
    .await;

    // Initialize response comes straight back on the socket.
    let init = next_json(&mut ws).await;
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["protocolVersion"], 1);

    // The connection-level SSE event arrives on the same socket.
    let conn_event = next_json(&mut ws).await;
    assert_eq!(conn_event["params"]["scope"], "connection");

    // A session-scoped request opens the session stream; its SSE event is
    // relayed back verbatim.
    send_json(
        &mut ws,
        json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":"sess-ws","prompt":[]}}),
    )
    .await;
    let sess_event = next_json(&mut ws).await;
    assert_eq!(sess_event["params"]["marker"], "sse-sess-ws");

    // The WebSocket ends; the bridge must close the backend connection.
    let _ = ws.close(None).await;
    drop(ws);

    let mut saw_init_post = false;
    let mut saw_prompt_post = false;
    let mut saw_delete = false;
    while let Some(r) = recv_bounded(requests).await {
        match r.method.as_str() {
            "POST" if r.body.contains("\"initialize\"") => {
                assert!(r.header("acp-connection-id").is_none());
                saw_init_post = true;
            }
            "POST" => {
                assert_eq!(r.header("acp-connection-id"), Some("conn-ws"));
                if r.body.contains("session/prompt") {
                    assert_eq!(r.header("acp-session-id"), Some("sess-ws"));
                    saw_prompt_post = true;
                }
            }
            "GET" => {
                assert_eq!(r.header("acp-connection-id"), Some("conn-ws"));
            }
            "DELETE" => {
                assert_eq!(r.header("acp-connection-id"), Some("conn-ws"));
                saw_delete = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_init_post, "initialize POST missing");
    assert!(saw_prompt_post, "session/prompt POST missing");
    assert!(saw_delete, "DELETE teardown missing");
}

#[tokio::test(flavor = "multi_thread")]
async fn ws_client_session_flow() {
    let (backend_addr, mut requests) = start_mock_backend().await;
    let ws_addr = start_ws_bridge(&backend_addr, None).await;
    let (ws, _resp) = connect_async(format!("ws://{ws_addr}/acp"))
        .await
        .expect("ws connect");
    session_flow(ws, &mut requests).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn wss_client_session_flow() {
    let pki = ServerPki::generate("wss");
    let (backend_addr, mut requests) = start_mock_backend().await;
    let ws_addr = start_ws_bridge(&backend_addr, Some(pki.tls())).await;
    let ws = connect_wss(ws_addr, &pki).await;
    session_flow(ws, &mut requests).await;
}

/// Two concurrent WebSocket connections are independent bridge sessions:
/// each gets its own initialize response, and backend SSE events are routed
/// to the socket that asked for the session — never the other one.
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_connections_are_independent() {
    let (backend_addr, mut requests) = start_mock_backend().await;
    let ws_addr = start_ws_bridge(&backend_addr, None).await;

    let (mut a, _) = connect_async(format!("ws://{ws_addr}/acp"))
        .await
        .expect("a");
    let (mut b, _) = connect_async(format!("ws://{ws_addr}/acp"))
        .await
        .expect("b");

    for ws in [&mut a, &mut b] {
        send_json(
            ws,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
        )
        .await;
    }
    for ws in [&mut a, &mut b] {
        assert_eq!(next_json(ws).await["result"]["protocolVersion"], 1);
    }
    // Consume both connection-level SSE events.
    for ws in [&mut a, &mut b] {
        assert_eq!(next_json(ws).await["params"]["scope"], "connection");
    }

    send_json(
        &mut a,
        json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":"sA","prompt":[]}}),
    )
    .await;
    send_json(
        &mut b,
        json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":"sB","prompt":[]}}),
    )
    .await;

    assert_eq!(next_json(&mut a).await["params"]["marker"], "sse-sA");
    assert_eq!(next_json(&mut b).await["params"]["marker"], "sse-sB");

    // Teardown: each socket close triggers its own backend DELETE.
    let _ = a.close(None).await;
    drop(a);
    let _ = b.close(None).await;
    drop(b);
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    let mut deletes = 0;
    while deletes < 2 {
        match tokio::time::timeout_at(deadline, requests.recv()).await {
            Ok(Some(r)) if r.method == "DELETE" => deletes += 1,
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    assert_eq!(
        deletes, 2,
        "each WebSocket close must DELETE its backend connection"
    );
}
