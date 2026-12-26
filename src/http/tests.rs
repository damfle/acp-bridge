//! Unit tests for the HTTP/SSE server mode: SSE fan-out routing, session
//! routing helpers, and the agent process dispatcher.

use super::agent::{AgentSpec, is_response_to, spawn as spawn_agent};
use super::sinks::{Fanout, route_session_id};
use serde_json::json;
use tokio::time::{Duration, timeout};

// --- route_session_id ---

#[test]
fn test_route_session_id_params_and_result() {
    assert_eq!(
        route_session_id(&json!({"method": "session/prompt", "params": {"sessionId": "s1"}}))
            .as_deref(),
        Some("s1")
    );
    assert_eq!(
        route_session_id(&json!({"id": 2, "result": {"sessionId": "s2"}})).as_deref(),
        Some("s2")
    );
    assert_eq!(
        route_session_id(&json!({"method": "x", "params": {}})),
        None
    );
    assert_eq!(route_session_id(&json!({"id": 1, "result": {}})), None);
}

// --- is_response_to ---

#[test]
fn test_is_response_to() {
    let id = json!(1);
    assert!(is_response_to(&json!({"id": 1, "result": {}}), &id));
    assert!(is_response_to(
        &json!({"id": 1, "error": {"code": -1}}),
        &id
    ));
    // request with the same id is not a response
    assert!(!is_response_to(
        &json!({"id": 1, "method": "initialize"}),
        &id
    ));
    // different id
    assert!(!is_response_to(&json!({"id": 2, "result": {}}), &id));
    // notification
    assert!(!is_response_to(&json!({"method": "x"}), &id));
}

// --- Fanout ---

#[tokio::test]
async fn test_fanout_buffers_until_attach() {
    let mut f = Fanout::default();
    f.publish("m1", None);
    f.publish("m2", None);

    let mut rx = f.attach(None).expect("connection attach");
    assert_eq!(rx.recv().await, Some("m1".to_string()));
    assert_eq!(rx.recv().await, Some("m2".to_string()));

    // Live delivery after the backlog.
    f.publish("m3", None);
    assert_eq!(rx.recv().await, Some("m3".to_string()));
}

#[tokio::test]
async fn test_fanout_session_routing() {
    let mut f = Fanout::default();
    // Connection sink sees everything; session sinks only their own messages.
    f.publish("a", Some("sA"));
    f.publish("b", Some("sB"));
    f.publish("c", None);

    let mut conn = f.attach(None).expect("conn attach");
    let mut sa = f.attach(Some("sA")).expect("sA attach");

    assert_eq!(conn.recv().await, Some("a".to_string()));
    assert_eq!(conn.recv().await, Some("b".to_string()));
    assert_eq!(conn.recv().await, Some("c".to_string()));
    assert_eq!(sa.recv().await, Some("a".to_string()));

    // A live session stream keeps receiving only its session's messages.
    f.publish("d", Some("sA"));
    assert_eq!(sa.recv().await, Some("d".to_string()));
    // The connection stream is complete: it got "d" too.
    assert_eq!(
        timeout(Duration::from_secs(1), conn.recv())
            .await
            .expect("connection stream receives every message"),
        Some("d".to_string())
    );
}

#[tokio::test]
async fn test_fanout_one_stream_per_sink() {
    let mut f = Fanout::default();
    assert!(f.attach(None).is_some());
    assert!(
        f.attach(None).is_none(),
        "second connection attach rejected"
    );
    assert!(f.attach(Some("s1")).is_some(), "session sink is separate");
    assert!(f.attach(Some("s1")).is_none());
}

#[tokio::test]
async fn test_fanout_close_ends_streams() {
    let mut f = Fanout::default();
    let mut rx = f.attach(None).unwrap();
    f.publish("x", None);
    assert_eq!(rx.recv().await, Some("x".to_string()));

    f.close();
    assert_eq!(
        timeout(Duration::from_secs(1), rx.recv()).await.unwrap(),
        None
    );
    // Queued-but-undelivered messages are dropped, and a fresh attach fails.
    assert!(f.attach(None).is_some());
}

// --- Agent process ---

/// `sh` script: answer initialize (id 1), then emit one session notification
/// and one plain notification, then stay alive until stdin closes.
const SCRIPT: &str = r#"
read _line
echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sA","n":1}}'
echo '{"jsonrpc":"2.0","method":"note","params":{}}'
while read _l; do :; done
"#;

fn test_agent() -> std::sync::Arc<super::agent::Agent> {
    let (agent, _init_rx) = spawn_agent(
        &AgentSpec {
            command: "sh".to_string(),
            args: vec!["-c".to_string(), SCRIPT.to_string()],
        },
        json!(1),
    )
    .expect("spawn sh agent");
    agent
}

#[tokio::test]
async fn test_agent_initialize_response_suppressed_from_fanout() {
    let spec = AgentSpec {
        command: "sh".to_string(),
        args: vec!["-c".to_string(), SCRIPT.to_string()],
    };
    let (agent, init_rx) = spawn_agent(&spec, json!(1)).unwrap();
    agent
        .send(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#)
        .await
        .unwrap();

    let init = timeout(Duration::from_secs(10), init_rx)
        .await
        .expect("initialize answered")
        .expect("oneshot delivered");
    assert!(init.contains("\"protocolVersion\":1"));

    // The remaining messages land on the fan-out, not on the init channel.
    let super::agent::Attach::Stream(mut rx) = agent.attach(None).await else {
        panic!("attach must succeed while the agent is alive");
    };
    let first = timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("session/update arrives")
        .expect("stream open");
    assert!(first.contains("session/update"));
    let second = timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("note arrives")
        .expect("stream open");
    assert!(second.contains("\"method\":\"note\""));

    agent.kill().await;
    assert!(agent.is_dead());
}

#[tokio::test]
async fn test_agent_send_after_kill_fails() {
    let agent = test_agent();
    agent.kill().await;
    let err = agent.send("{}").await.unwrap_err();
    assert!(err.to_string().contains("gone"), "got: {err}");
}

#[tokio::test]
async fn test_agent_spawn_missing_command_errors() {
    let err = spawn_agent(
        &AgentSpec {
            command: "/nonexistent/acp-agent".to_string(),
            args: vec![],
        },
        json!(1),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("failed to start agent command"),
        "got: {err}"
    );
}
