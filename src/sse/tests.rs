//! Unit and property tests for the SSE stream parser.

use super::*;
use serde_json::json;

#[test]
fn test_normalize_endpoint_empty_path() {
    assert_eq!(
        normalize_endpoint("http://localhost:3000"),
        "http://localhost:3000/acp"
    );
}

#[test]
fn test_normalize_endpoint_with_trailing_slash() {
    assert_eq!(
        normalize_endpoint("http://localhost:3000/"),
        "http://localhost:3000/acp"
    );
}

#[test]
fn test_normalize_endpoint_already_has_acp() {
    assert_eq!(
        normalize_endpoint("http://localhost:3000/acp"),
        "http://localhost:3000/acp"
    );
}

#[test]
fn test_normalize_endpoint_with_path() {
    assert_eq!(
        normalize_endpoint("http://localhost:3000/api"),
        "http://localhost:3000/api/acp"
    );
}

#[test]
fn test_find_event_boundary_double_newline() {
    let buf = "data: hello\n\ndata: world\n\n";
    assert_eq!(find_event_boundary(buf), Some(13));
}

#[test]
fn test_find_event_boundary_crlf() {
    let buf = "data: hello\r\n\r\ndata: world\r\n\r\n";
    assert_eq!(find_event_boundary(buf), Some(15));
}

#[test]
fn test_find_event_boundary_none() {
    let buf = "data: incomplete";
    assert_eq!(find_event_boundary(buf), None);
}

#[test]
fn test_extract_data_lines_simple() {
    let event = "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n\n";
    let lines = extract_data_lines(event);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0], "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}");
}

#[test]
fn test_extract_data_lines_with_space() {
    let event = "data: {\"key\":\"value\"}\n\n";
    let lines = extract_data_lines(event);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0], "{\"key\":\"value\"}");
}

#[test]
fn test_extract_data_lines_comment() {
    let event = ": keepalive\n\ndata: hello\n\n";
    let lines = extract_data_lines(event);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0], "hello");
}

#[test]
fn test_extract_data_lines_multiple_data() {
    let event = "data: line1\ndata: line2\n\n";
    let lines = extract_data_lines(event);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0], "line1\nline2");
}

#[test]
fn test_extract_data_lines_empty() {
    let event = ": comment only\n\n";
    let lines = extract_data_lines(event);
    assert!(lines.is_empty());
}

#[test]
fn test_extract_data_lines_event_field() {
    let event = "event: message\ndata: {\"test\":true}\n\n";
    let lines = extract_data_lines(event);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0], "{\"test\":true}");
}

#[test]
fn test_extract_data_lines_id_field() {
    let event = "id: 42\ndata: payload\n\n";
    let lines = extract_data_lines(event);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0], "payload");
}

#[test]
fn test_extract_session_id_present() {
    let msg = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "session/prompt",
        "params": { "sessionId": "abc-123", "prompt": [] }
    });
    assert_eq!(extract_session_id(&msg), Some("abc-123".to_string()));
}

#[test]
fn test_extract_session_id_absent() {
    let msg = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {}
    });
    assert_eq!(extract_session_id(&msg), None);
}

#[test]
fn test_extract_session_id_notification() {
    let msg = json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": { "sessionId": "sess-456", "update": {} }
    });
    assert_eq!(extract_session_id(&msg), Some("sess-456".to_string()));
}

#[test]
fn test_extract_session_id_response_no_params() {
    let msg = json!({ "jsonrpc": "2.0", "id": 1, "result": {} });
    assert_eq!(extract_session_id(&msg), None);
}

#[test]
fn test_sse_parsing_full_event() {
    let event = "data: {\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"s1\"}}\n\n";
    let lines = extract_data_lines(event);
    assert_eq!(lines.len(), 1);
    let parsed: Value = serde_json::from_str(&lines[0]).unwrap();
    assert_eq!(parsed["method"], "session/update");
    assert_eq!(parsed["params"]["sessionId"], "s1");
}

#[test]
fn test_sse_parsing_chunked_delivery() {
    let chunk1 = "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"res";
    let chunk2 = "ult\":{}}\n\n";

    let mut buffer = String::new();
    buffer.push_str(chunk1);
    assert_eq!(find_event_boundary(&buffer), None);

    buffer.push_str(chunk2);
    let boundary = find_event_boundary(&buffer).unwrap();
    let event_text = &buffer[..boundary];
    let lines = extract_data_lines(event_text);
    assert_eq!(lines.len(), 1);
    let parsed: Value = serde_json::from_str(&lines[0]).unwrap();
    assert_eq!(parsed["id"], 1);
}

#[test]
fn test_sse_parsing_multiple_events_in_buffer() {
    let buffer = "data: first\n\ndata: second\n\n";
    let mut remaining = buffer.to_string();
    let mut events = Vec::new();

    while let Some(boundary) = find_event_boundary(&remaining) {
        events.push(remaining[..boundary].to_string());
        remaining = remaining[boundary..].to_string();
    }

    assert_eq!(events.len(), 2);
    assert_eq!(extract_data_lines(&events[0])[0], "first");
    assert_eq!(extract_data_lines(&events[1])[0], "second");
}

#[test]
fn test_json_rpc_message_detection() {
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}});
    assert!(req.get("id").is_some());
    assert_eq!(
        req.get("method").and_then(|m| m.as_str()),
        Some("initialize")
    );

    let notif = json!({"jsonrpc": "2.0", "method": "session/update", "params": {}});
    assert!(notif.get("id").is_none());
    assert!(notif.get("method").is_some());

    let resp = json!({"jsonrpc": "2.0", "id": 1, "result": {}});
    assert!(resp.get("id").is_some());
    assert!(resp.get("method").is_none());
}

#[test]
fn test_keepalive_comment_ignored() {
    let event = ": keep-alive\n\n";
    let lines = extract_data_lines(event);
    assert!(lines.is_empty());
}

#[test]
fn test_crlf_line_endings() {
    let event = "data: hello\r\n\r\n";
    let lines = extract_data_lines(event);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0], "hello");
}

#[test]
fn test_extract_session_id_v2_session_cancel() {
    // v2 draft session/cancel keeps the session id at params.sessionId
    let msg = json!({
        "jsonrpc": "2.0",
        "id": 9,
        "method": "session/cancel",
        "params": { "sessionId": "sess-v2" }
    });
    assert_eq!(extract_session_id(&msg), Some("sess-v2".to_string()));
}

#[test]
fn test_extract_session_id_v2_update_uses_top_level_session_id() {
    // v2 session/update may carry senderSessionId/recipientSessionId inside
    // params.update (sub-agent messages); routing must use the top-level
    // params.sessionId, never the nested ones.
    let msg = json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "parent",
            "update": {
                "sessionUpdate": "session_message",
                "messageId": "m1",
                "senderSessionId": "parent",
                "recipientSessionId": "child",
                "content": [{ "type": "text", "text": "hi" }]
            }
        }
    });
    assert_eq!(extract_session_id(&msg), Some("parent".to_string()));
}

#[test]
fn test_extract_session_id_v2_session_new_absent() {
    let msg = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "session/new",
        "params": { "cwd": "/tmp/project" }
    });
    assert_eq!(extract_session_id(&msg), None);
}

#[test]
fn test_extract_session_id_connection_scoped_cancel_request() {
    // $/cancel_request is connection-scoped in both v1 and v2
    let msg = json!({
        "jsonrpc": "2.0",
        "method": "$/cancel_request",
        "params": { "requestId": 3 }
    });
    assert_eq!(extract_session_id(&msg), None);
}

mod proptests {
    use crate::sse::{extract_data_lines, find_event_boundary};
    use proptest::prelude::*;

    /// Drain all complete events from `rest`, then the trailing remainder
    fn events_whole(text: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut rest = text.to_string();
        while let Some(end) = find_event_boundary(&rest) {
            out.extend(extract_data_lines(&rest[..end]));
            rest = rest[end..].to_string();
        }
        out.extend(extract_data_lines(&rest));
        out
    }

    /// Same, but with the input fed in two chunks at `split`
    fn events_chunked(text: &str, split: usize) -> Vec<String> {
        let split = split.min(text.len());
        let (a, b) = text.split_at(split);
        let mut buffer = String::new();
        let mut out = Vec::new();
        for chunk in [a, b] {
            buffer.push_str(chunk);
            while let Some(end) = find_event_boundary(&buffer) {
                out.extend(extract_data_lines(&buffer[..end]));
                buffer = buffer[end..].to_string();
            }
        }
        out.extend(extract_data_lines(&buffer));
        out
    }

    proptest! {
        /// Reassembly invariant: an SSE stream fed in arbitrary chunks yields
        /// exactly the same data lines as the same stream fed whole.
        #[test]
        fn sse_reassembly_is_chunk_invariant(text in "[ -~\r\n]*", split in 0..2048usize) {
            prop_assert_eq!(events_chunked(&text, split), events_whole(&text));
        }
    }
}
