//! Unit tests for the bridge module.

use super::backend::post_message;
use super::*;
use crate::client::build_state;
use crate::error::Error;
use crate::server::HealthState;
use serde_json::json;

#[test]
fn test_is_initialize_request_v1_shape() {
    let msg = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "clientInfo": { "name": "v1-app", "version": "1.0.0" },
            "clientCapabilities": { "fs": { "readTextFile": true } }
        }
    });
    assert!(is_initialize_request(&msg));
}

#[test]
fn test_is_initialize_request_v2_shape() {
    let msg = json!({
        "jsonrpc": "2.0",
        "id": 0,
        "method": "initialize",
        "params": {
            "protocolVersion": 2,
            "info": { "name": "v2-app", "version": "2.0.0" },
            "capabilities": {}
        }
    });
    assert!(is_initialize_request(&msg));
}

#[test]
fn test_is_initialize_request_rejects_non_requests() {
    // notification (no id) — not a request
    assert!(!is_initialize_request(&json!({
        "jsonrpc": "2.0", "method": "initialize", "params": {}
    })));
    // response (no method)
    assert!(!is_initialize_request(
        &json!({ "jsonrpc": "2.0", "id": 1, "result": {} })
    ));
    // other request
    assert!(!is_initialize_request(&json!({
        "jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {}
    })));
}

#[tokio::test]
async fn test_post_message_without_initialize_errors() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let state = build_state(
        "http://127.0.0.1:1",
        &crate::tls::TlsConfig::default(),
        tx,
        HealthState::new(),
    )
    .unwrap();
    let err = post_message(&state, "{}", None).await.unwrap_err();
    assert!(
        matches!(err, Error::NoConnectionId),
        "expected NoConnectionId, got {err:?}"
    );
}

#[tokio::test]
async fn test_mark_session_open_only_once() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let state = build_state(
        "http://127.0.0.1:1",
        &crate::tls::TlsConfig::default(),
        tx,
        HealthState::new(),
    )
    .unwrap();
    assert!(!state.mark_session_open("s1").await);
    assert!(state.mark_session_open("s1").await);
    assert!(!state.mark_session_open("s2").await);
}

#[tokio::test]
async fn test_state_not_ready_before_initialize() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let state = build_state(
        "http://127.0.0.1:1",
        &crate::tls::TlsConfig::default(),
        tx,
        HealthState::new(),
    )
    .unwrap();
    assert!(!state.is_ready());
    assert_eq!(state.negotiated_version().await, None);
}

#[tokio::test]
async fn test_process_client_line_blank_and_invalid_are_skipped() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let state = build_state(
        "http://127.0.0.1:1",
        &crate::tls::TlsConfig::default(),
        tx,
        HealthState::new(),
    )
    .unwrap();
    let handles = SseHandles::default();
    // Blank lines and unparseable JSON are logged and skipped: no error,
    // no network traffic, no SSE tasks.
    process_client_line(&state, &handles, "   ").await.unwrap();
    process_client_line(&state, &handles, "not json at all")
        .await
        .unwrap();
    assert!(handles.lock().await.is_empty());
}

#[tokio::test]
async fn test_process_client_line_before_initialize_errors() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let state = build_state(
        "http://127.0.0.1:1",
        &crate::tls::TlsConfig::default(),
        tx,
        HealthState::new(),
    )
    .unwrap();
    let handles = SseHandles::default();
    let err = process_client_line(&state, &handles, r#"{"id":2,"method":"session/new"}"#)
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::NoConnectionId),
        "expected NoConnectionId, got {err:?}"
    );
}

#[tokio::test]
async fn test_close_connection_without_handshake_is_noop() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let state = build_state(
        "http://127.0.0.1:1",
        &crate::tls::TlsConfig::default(),
        tx,
        HealthState::new(),
    )
    .unwrap();
    // No connection ID: nothing is sent, no error, nothing spawned to fail.
    close_connection(&state).await;
}
