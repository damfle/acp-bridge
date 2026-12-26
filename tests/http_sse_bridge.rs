//! End-to-end tests for the `http` bridge mode: an ACP HTTP/SSE client
//! (POST/GET/DELETE on /acp) against a mock stdio agent script, plus a
//! composition test proving the stdio bridge mode can consume this endpoint
//! exactly like a native ACP backend.

use acp_bridge::bridge::{self, process_stdin};
use acp_bridge::client::build_state;
use acp_bridge::config::HttpConfig;
use acp_bridge::http::run_http_server;
use acp_bridge::server::HealthState;
use acp_bridge::tls::TlsConfig;
use futures::StreamExt;
use serde_json::Value;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::BufReader;
use tokio::net::TcpListener;
use tokio::sync::mpsc;

const TIMEOUT: Duration = Duration::from_secs(10);

/// Mock stdio ACP agent: answers `initialize` (id 1), then for every further
/// client message emits one session notification and one plain response.
const AGENT_SCRIPT: &str = r#"
read _line
echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'
read _line
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sX","n":1}}'
echo '{"jsonrpc":"2.0","id":2,"result":{"stopReason":"end_turn"}}'
while read _line; do
  echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sX","n":2}}'
done
"#;

/// Start an HTTP/SSE bridge with the mock agent; returns its address.
async fn start_http_bridge() -> (SocketAddr, HealthState) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let health = HealthState::new();
    tokio::spawn(run_http_server(
        listener,
        HttpConfig {
            listen: addr.to_string(),
            command: "sh".to_string(),
            args: vec!["-c".to_string(), AGENT_SCRIPT.to_string()],
        },
        health.clone(),
    ));
    (addr, health)
}

async fn read_sse_event<S>(stream: &mut S) -> Value
where
    S: futures::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Unpin,
{
    let mut buf = String::new();
    while !buf.contains("\n\n") {
        let chunk = tokio::time::timeout(TIMEOUT, stream.next())
            .await
            .expect("SSE event timeout")
            .expect("SSE stream error")
            .expect("SSE chunk");
        buf.push_str(&String::from_utf8_lossy(&chunk));
    }
    // First complete `data:` payload in the buffer.
    let payload: String = buf
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .collect::<Vec<_>>()
        .join("\n");
    serde_json::from_str(&payload).expect("SSE data is JSON")
}

#[tokio::test(flavor = "multi_thread")]
async fn http_sse_client_session_flow() {
    let (addr, health) = start_http_bridge().await;
    let url = format!("http://{addr}/acp");
    let client = reqwest::Client::new();

    // 1. initialize (no connection header) → 200 JSON + acp-connection-id
    let init_body =
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}"#;
    let resp = client
        .post(&url)
        .header("content-type", "application/json")
        .body(init_body.to_string())
        .send()
        .await
        .expect("initialize POST");
    assert_eq!(resp.status(), 200);
    let conn_id = resp
        .headers()
        .get("acp-connection-id")
        .expect("connection id header")
        .to_str()
        .unwrap()
        .to_string();
    let init: Value = resp.json().await.expect("initialize JSON response");
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["protocolVersion"], 1);
    assert!(health.is_ready(), "successful initialize marks readiness");

    // 2. connection-level SSE stream
    let sse = client
        .get(&url)
        .header("acp-connection-id", &conn_id)
        .send()
        .await
        .expect("connection GET");
    assert_eq!(sse.status(), 200);
    assert_eq!(
        sse.headers()["content-type"],
        "text/event-stream",
        "GET must answer as SSE"
    );
    let mut sse = sse.bytes_stream();

    // 3. follow-up POST → 202; responses/notifications arrive on SSE
    let prompt =
        r#"{"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":"sX"}}"#;
    let resp = client
        .post(&url)
        .header("content-type", "application/json")
        .header("acp-connection-id", &conn_id)
        .body(prompt.to_string())
        .send()
        .await
        .expect("prompt POST");
    assert_eq!(resp.status(), 202);

    let note = read_sse_event(&mut sse).await;
    assert_eq!(note["method"], "session/update");
    assert_eq!(note["params"]["sessionId"], "sX");
    let result = read_sse_event(&mut sse).await;
    assert_eq!(result["result"]["stopReason"], "end_turn");

    // 4. a session stream over the same live connection works too
    let sess = client
        .get(&url)
        .header("acp-connection-id", &conn_id)
        .header("acp-session-id", "sX")
        .send()
        .await
        .expect("session GET");
    assert_eq!(sess.status(), 200);
    let mut sess = sess.bytes_stream();
    let again = read_sse_event(&mut sess).await;
    assert_eq!(again["params"]["n"], 1);

    // 5. DELETE tears the connection down: 404 afterwards
    let del = client
        .delete(&url)
        .header("acp-connection-id", &conn_id)
        .send()
        .await
        .expect("DELETE");
    assert_eq!(del.status(), 202);
    let after = client
        .post(&url)
        .header("acp-connection-id", &conn_id)
        .body(prompt.to_string())
        .send()
        .await
        .expect("POST after DELETE");
    assert_eq!(after.status(), 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn http_sse_rejects_bad_requests() {
    let (addr, _health) = start_http_bridge().await;
    let url = format!("http://{addr}/acp");
    let client = reqwest::Client::new();

    // First POST without connection header must be initialize
    let resp = client
        .post(&url)
        .body(r#"{"jsonrpc":"2.0","id":1,"method":"session/new"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);

    // Invalid JSON body
    let resp = client.post(&url).body("not json").send().await.unwrap();
    assert_eq!(resp.status(), 400);

    // GET/DELETE without connection header
    let resp = client.get(&url).send().await.unwrap();
    assert_eq!(resp.status(), 400);
    let resp = client.delete(&url).send().await.unwrap();
    assert_eq!(resp.status(), 400);

    // Unknown connection id
    let resp = client
        .get(&url)
        .header("acp-connection-id", "nope")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);

    // Other paths 404
    let resp = client
        .get(format!("http://{addr}/other"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
}

/// Composition: the stdio bridge mode pointed at this endpoint must complete
/// its full flow (initialize via POST body, responses via SSE, DELETE on
/// stdin EOF) — the contract match is what makes the three modes composable.
#[tokio::test(flavor = "multi_thread")]
async fn stdio_bridge_over_http_bridge_mode() {
    let (addr, _health) = start_http_bridge().await;

    let (stdout_tx, mut stdout_rx) = mpsc::unbounded_channel::<String>();
    let state = build_state(
        &format!("http://{addr}"),
        &TlsConfig::default(),
        stdout_tx,
        HealthState::new(),
    )
    .expect("build state");
    let handles = bridge::SseHandles::default();

    let script = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1}}\n\
                   {\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/prompt\",\"params\":{\"sessionId\":\"sX\"}}\n";
    let st = state.clone();
    let hs = handles.clone();
    let run = tokio::spawn(async move { process_stdin(st, hs, BufReader::new(&script[..])).await });

    // stdout: initialize response, then the session notification and result.
    let mut lines = Vec::new();
    for _ in 0..3 {
        let line = tokio::time::timeout(TIMEOUT, stdout_rx.recv())
            .await
            .expect("stdout line timeout")
            .expect("stdout open");
        lines.push(line);
    }
    let init: Value = serde_json::from_str(&lines[0]).expect("init line JSON");
    assert_eq!(init["result"]["protocolVersion"], 1);
    let has_update = lines[1..].iter().any(|l| {
        serde_json::from_str::<Value>(l)
            .map(|v| v.get("method").and_then(Value::as_str) == Some("session/update"))
            .unwrap_or(false)
    });
    assert!(
        has_update,
        "session notification must reach stdout: {lines:?}"
    );

    run.await
        .expect("bridge task")
        .expect("process_stdin must succeed (DELETE on EOF)");

    {
        let hs = handles.lock().await;
        for h in hs.iter() {
            h.abort();
        }
    }
}
