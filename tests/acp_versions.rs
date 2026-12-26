//! End-to-end compatibility tests: ACP v1 and ACP v2 (draft) client scripts
//! driven through the bridge against a mock ACP HTTP/SSE backend.
//!
//! The bridge must forward both protocol versions faithfully. What it
//! inspects — NDJSON framing, the `initialize` method, `params.sessionId`,
//! and the `acp-connection-id` / `acp-session-id` headers — is identical in
//! v1 and v2, so both scripts below must flow through unchanged.

use acp_bridge::bridge::process_stdin;
use acp_bridge::client::build_state;
use acp_bridge::server::HealthState;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, mpsc};

const TIMEOUT: Duration = Duration::from_secs(10);

/// One HTTP request received by the mock backend.
#[derive(Debug, Clone)]
struct Recorded {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

impl Recorded {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }

    fn body_json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
}

/// Mock ACP HTTP/SSE backend: POST `initialize` (no connection header) gets a
/// 200 JSON response with an `acp-connection-id` header; other POSTs get 202;
/// GET gets a single SSE event (connection- or session-scoped); DELETE gets 202.
struct MockBackend {
    addr: String,
    requests: mpsc::UnboundedReceiver<Recorded>,
}

async fn start_mock() -> MockBackend {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("mock bind");
    let addr = listener.local_addr().expect("mock addr").to_string();
    let (tx, rx) = mpsc::unbounded_channel::<Recorded>();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let tx = tx.clone();
            tokio::spawn(async move { handle_conn(socket, tx).await });
        }
    });
    MockBackend { addr, requests: rx }
}

/// Handle one HTTP connection: read a single request, record it, respond, close.
async fn handle_conn(mut socket: TcpStream, tx: mpsc::UnboundedSender<Recorded>) {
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
    let path = parts.next().unwrap_or_default().to_string();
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
        path,
        headers: headers.clone(),
        body: body_str.clone(),
    });

    if method == "GET" {
        // SSE stream: one canned event, then close (body reads until EOF).
        let _ = socket
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
            )
            .await;
        let event = match session_id.as_deref() {
            Some(_) => {
                "data: {\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"stopReason\":\"end_turn\"}}\n\n"
            }
            None => {
                "data: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"sessionId\":\"sess-mock\"}}\n\n"
            }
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
        let proto = parsed
            .pointer("/params/protocolVersion")
            .and_then(Value::as_u64)
            .unwrap_or(1);
        // Answer with the response shape of the requested protocol version.
        let result = if proto == 2 {
            "{\"protocolVersion\":2,\"info\":{\"name\":\"mock\",\"version\":\"0.0.0\"},\"capabilities\":{}}"
        } else {
            "{\"protocolVersion\":1,\"agentCapabilities\":{},\"authMethods\":[]}"
        };
        let resp_body = format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{result}}}");
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nacp-connection-id: conn-test\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{resp_body}",
            resp_body.len()
        );
        let _ = socket.write_all(resp.as_bytes()).await;
    } else {
        let _ = socket
            .write_all(b"HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
            .await;
    }
}

struct BridgeRun {
    stdout_lines: Vec<String>,
    requests: Vec<Recorded>,
    negotiated: Option<u16>,
    ready: bool,
}

async fn recv_bounded<T>(rx: &mut mpsc::UnboundedReceiver<T>) -> Option<T> {
    tokio::time::timeout(TIMEOUT, rx.recv())
        .await
        .ok()
        .flatten()
}

/// Feed `script` (NDJSON lines) through the bridge against the mock backend,
/// then collect the stdout lines and the HTTP requests the mock received.
async fn run_bridge(
    script: &str,
    backend: &mut MockBackend,
    expected_requests: usize,
    expected_stdout: usize,
) -> BridgeRun {
    let (stdout_tx, mut stdout_rx) = mpsc::unbounded_channel::<String>();
    let state = build_state(
        &format!("http://{}", backend.addr),
        &acp_bridge::tls::TlsConfig::default(),
        stdout_tx,
        HealthState::new(),
    )
    .expect("bridge state");
    let handles: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));

    let bytes = script.as_bytes().to_vec();
    let st = state.clone();
    let hs = handles.clone();
    let bridge_task =
        tokio::spawn(async move { process_stdin(st, hs, BufReader::new(&bytes[..])).await });

    let result = bridge_task.await.expect("bridge task panicked");
    assert!(result.is_ok(), "bridge returned error: {:?}", result.err());

    // Collect stdout first, while the SSE reader tasks are still alive.
    let mut stdout_lines = Vec::new();
    for _ in 0..expected_stdout {
        match recv_bounded(&mut stdout_rx).await {
            Some(line) => stdout_lines.push(line),
            None => break,
        }
    }

    let mut requests = Vec::new();
    for _ in 0..expected_requests {
        match recv_bounded(&mut backend.requests).await {
            Some(r) => requests.push(r),
            None => break,
        }
    }

    let negotiated = state.negotiated_version().await;
    let ready = state.is_ready();

    {
        let hs = handles.lock().await;
        for h in hs.iter() {
            h.abort();
        }
    }
    drop(state);

    BridgeRun {
        stdout_lines,
        requests,
        negotiated,
        ready,
    }
}

fn find_post_by_method<'a>(run: &'a BridgeRun, method: &str) -> &'a Recorded {
    run.requests
        .iter()
        .find(|r| {
            r.method == "POST"
                && r.body_json().get("method").and_then(Value::as_str) == Some(method)
        })
        .unwrap_or_else(|| panic!("no POST for method {method}"))
}

fn assert_bodies_verbatim(run: &BridgeRun, script: &str) {
    let mut posted: Vec<Value> = run
        .requests
        .iter()
        .filter(|r| r.method == "POST")
        .map(Recorded::body_json)
        .collect();
    let mut input: Vec<Value> = script
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("script line is JSON"))
        .collect();
    posted.sort_by_key(|v| v.to_string());
    input.sort_by_key(|v| v.to_string());
    assert_eq!(posted, input, "every stdin line must be POSTed verbatim");
}

/// A v1 client: `protocolVersion: 1`, `clientInfo`/`clientCapabilities`,
/// `notifications/initialized`, session/new, session/prompt, a
/// `$/cancel_request`, and a permission response (no params).
const V1_SCRIPT: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientInfo":{"name":"v1-app","version":"1.0.0"},"clientCapabilities":{"fs":{"readTextFile":true,"writeTextFile":true},"terminal":{}}}}
{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}
{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/tmp/project","mcpServers":[]}}
{"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"sess-v1","prompt":[{"role":"user","content":[{"type":"text","text":"hello"}]}]}}
{"jsonrpc":"2.0","method":"$/cancel_request","params":{"requestId":3}}
{"jsonrpc":"2.0","id":10,"result":{"outcome":{"outcome":"selected","optionId":"allow"}}}
"#;

/// A v2 draft client: `protocolVersion: 2`, `info`/`capabilities`,
/// session/new, session/prompt, the v2-only `session/cancel` and `auth/login`.
const V2_SCRIPT: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":2,"info":{"name":"v2-app","version":"2.0.0"},"capabilities":{}}}
{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/tmp/project"}}
{"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"sess-v2","prompt":[{"type":"text","text":"hello"}]}}
{"jsonrpc":"2.0","id":4,"method":"session/cancel","params":{"sessionId":"sess-v2"}}
{"jsonrpc":"2.0","id":5,"method":"auth/login","params":{"methodId":"oidc"}}
"#;

#[tokio::test(flavor = "multi_thread")]
async fn acp_v1_client_flow() {
    let mut backend = start_mock().await;
    // 6 POSTs + 2 GET SSE streams + 1 DELETE; stdout: init response + 2 SSE events
    let run = run_bridge(V1_SCRIPT, &mut backend, 9, 3).await;

    // The negotiated version (from result.protocolVersion) is recorded
    assert_eq!(run.negotiated, Some(1));
    // A successful initialize marks the bridge ready
    assert!(run.ready);

    let init = find_post_by_method(&run, "initialize");
    assert_eq!(init.path, "/acp");
    assert!(init.header("acp-connection-id").is_none());
    assert_eq!(init.body_json()["params"]["protocolVersion"], 1);
    assert_eq!(
        init.header("content-type"),
        Some("application/json"),
        "initialize POST must be JSON"
    );

    // Every request after initialize carries the connection id from the
    // initialize response header
    for r in &run.requests {
        if r.method == "POST"
            && r.body_json().get("method").and_then(Value::as_str) != Some("initialize")
        {
            assert_eq!(r.header("acp-connection-id"), Some("conn-test"));
        }
        assert_eq!(r.path, "/acp");
    }

    // Session-scoped request: session header set, session SSE stream opened
    let prompt = find_post_by_method(&run, "session/prompt");
    assert_eq!(prompt.header("acp-session-id"), Some("sess-v1"));
    assert!(
        run.requests
            .iter()
            .any(|r| r.method == "GET" && r.header("acp-session-id") == Some("sess-v1"))
    );

    // Connection-scoped messages carry no session header
    for m in [
        "notifications/initialized",
        "session/new",
        "$/cancel_request",
    ] {
        let r = find_post_by_method(&run, m);
        assert!(
            r.header("acp-session-id").is_none(),
            "{m} must not carry a session id"
        );
    }
    // A client response (e.g. permission answer) has no params: no session header
    let response = run
        .requests
        .iter()
        .find(|r| {
            r.method == "POST"
                && r.body_json().get("method").is_none()
                && r.body_json().get("result").is_some()
        })
        .expect("permission response POST");
    assert!(response.header("acp-session-id").is_none());

    // Exactly one connection-level SSE stream, asking for event-stream
    let conn_streams: Vec<&Recorded> = run
        .requests
        .iter()
        .filter(|r| r.method == "GET" && r.header("acp-session-id").is_none())
        .collect();
    assert_eq!(conn_streams.len(), 1);
    assert_eq!(
        conn_streams[0].header("acp-connection-id"),
        Some("conn-test")
    );
    assert!(
        conn_streams[0]
            .header("accept")
            .unwrap_or("")
            .contains("text/event-stream")
    );

    // DELETE on stdin EOF
    let delete = run
        .requests
        .iter()
        .find(|r| r.method == "DELETE")
        .expect("DELETE on EOF");
    assert_eq!(delete.header("acp-connection-id"), Some("conn-test"));

    assert_bodies_verbatim(&run, V1_SCRIPT);

    // stdout: initialize response first, then one NDJSON line per SSE event
    assert_eq!(
        run.stdout_lines.len(),
        3,
        "stdout lines: {:?}",
        run.stdout_lines
    );
    let init_resp: Value = serde_json::from_str(&run.stdout_lines[0]).expect("init response JSON");
    assert_eq!(init_resp["result"]["protocolVersion"], 1);
    let mut saw_session_new_result = false;
    let mut saw_prompt_result = false;
    for line in &run.stdout_lines[1..] {
        let v: Value = serde_json::from_str(line).expect("SSE event JSON");
        if v.get("result").and_then(|r| r.get("sessionId")).is_some() {
            saw_session_new_result = true;
        }
        if v.get("result").and_then(|r| r.get("stopReason")).is_some() {
            saw_prompt_result = true;
        }
    }
    assert!(
        saw_session_new_result,
        "session/new result must arrive on the connection stream"
    );
    assert!(
        saw_prompt_result,
        "prompt result must arrive on the session stream"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn acp_v2_draft_client_flow() {
    let mut backend = start_mock().await;
    // 5 POSTs + 2 GET SSE streams + 1 DELETE; stdout: init response + 2 SSE events
    let run = run_bridge(V2_SCRIPT, &mut backend, 8, 3).await;

    assert_eq!(run.negotiated, Some(2));
    assert!(run.ready);

    let init = find_post_by_method(&run, "initialize");
    assert_eq!(init.body_json()["params"]["protocolVersion"], 2);
    assert!(init.body_json()["params"].get("info").is_some());

    // session/prompt is session-scoped in v2 as well
    let prompt = find_post_by_method(&run, "session/prompt");
    assert_eq!(prompt.header("acp-session-id"), Some("sess-v2"));
    assert!(
        run.requests
            .iter()
            .any(|r| r.method == "GET" && r.header("acp-session-id") == Some("sess-v2"))
    );

    // v2-only session/cancel is session-scoped too
    let cancel = find_post_by_method(&run, "session/cancel");
    assert_eq!(cancel.header("acp-session-id"), Some("sess-v2"));

    // v2-only auth/login and v2 session/new are connection-scoped
    for m in ["session/new", "auth/login"] {
        let r = find_post_by_method(&run, m);
        assert!(
            r.header("acp-session-id").is_none(),
            "{m} must not carry a session id"
        );
        assert_eq!(r.header("acp-connection-id"), Some("conn-test"));
    }

    // One connection-level SSE stream + DELETE on EOF
    assert!(
        run.requests
            .iter()
            .any(|r| r.method == "GET" && r.header("acp-session-id").is_none())
    );
    assert!(run.requests.iter().any(|r| r.method == "DELETE"));

    assert_bodies_verbatim(&run, V2_SCRIPT);

    assert_eq!(
        run.stdout_lines.len(),
        3,
        "stdout lines: {:?}",
        run.stdout_lines
    );
    let init_resp: Value = serde_json::from_str(&run.stdout_lines[0]).expect("init response JSON");
    assert_eq!(init_resp["result"]["protocolVersion"], 2);
}
