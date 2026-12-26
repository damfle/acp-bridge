//! SSE (Server-Sent Events) stream parsing: reads an HTTP response body
//! as a byte stream, splits it into SSE events, and extracts `data:` lines.

use crate::error::Result;
use bytes::Bytes;
use futures::StreamExt;
use serde_json::Value;

/// Header name for the ACP connection ID
pub const HEADER_CONNECTION_ID: &str = "acp-connection-id";
/// Header name for the ACP session ID
pub const HEADER_SESSION_ID: &str = "acp-session-id";

/// Read an SSE stream from an HTTP response and forward each event's data
/// payload as NDJSON lines via the `send` callback.
///
/// # Errors
///
/// Returns an error if the underlying HTTP body stream fails.
///
/// # Examples
///
/// ```
/// # fn main() -> acp_bridge::Result<()> {
/// # let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
/// # rt.block_on(run())?;
/// # Ok(())
/// # }
/// # async fn run() -> acp_bridge::Result<()> {
/// use acp_bridge::sse::read_sse_stream;
/// use tokio::io::{AsyncReadExt, AsyncWriteExt};
/// use tokio::net::TcpListener;
///
/// let listener = TcpListener::bind("127.0.0.1:0").await?;
/// let addr = listener.local_addr()?;
/// tokio::spawn(async move {
///     let (mut sock, _) = listener.accept().await.unwrap();
///     let mut buf = [0u8; 1024];
///     let _ = sock.read(&mut buf).await;
///     sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: 13\r\n\r\ndata: hello\n\n")
///         .await
///         .unwrap();
/// });
///
/// let resp = reqwest::Client::new()
///     .get(format!("http://{addr}/"))
///     .send()
///     .await?;
/// let mut lines = Vec::new();
/// read_sse_stream(resp, |line| lines.push(line)).await?;
/// assert_eq!(lines, vec!["hello".to_string()]);
/// # Ok(())
/// # }
/// ```
pub async fn read_sse_stream<F>(response: reqwest::Response, mut send: F) -> Result<()>
where
    F: FnMut(String),
{
    let mut stream = response.bytes_stream();
    let mut buffer = String::new();

    while let Some(chunk_result) = stream.next().await {
        let chunk: Bytes = chunk_result?;
        let text = String::from_utf8_lossy(&chunk);
        buffer.push_str(&text);

        while let Some(event_end) = find_event_boundary(&buffer) {
            let event_text = buffer[..event_end].to_string();
            buffer = buffer[event_end..].to_string();

            for data_line in extract_data_lines(&event_text) {
                if !data_line.is_empty() {
                    send(data_line);
                }
            }
        }
    }

    // Process any remaining data in the buffer
    if !buffer.trim().is_empty() {
        for data_line in extract_data_lines(&buffer) {
            if !data_line.is_empty() {
                send(data_line);
            }
        }
    }

    Ok(())
}

/// Find the boundary of a complete SSE event (double newline).
/// Returns the byte index just past the boundary.
///
/// # Examples
///
/// ```
/// use acp_bridge::sse::find_event_boundary;
///
/// assert_eq!(find_event_boundary("data: hi\n\nrest"), Some(10));
/// assert_eq!(find_event_boundary("data: hi\r\n\r\nrest"), Some(12));
/// assert_eq!(find_event_boundary("data: incomplete"), None);
/// ```
pub fn find_event_boundary(buffer: &str) -> Option<usize> {
    if let Some(pos) = buffer.find("\n\n") {
        Some(pos + 2)
    } else {
        buffer.find("\r\n\r\n").map(|pos| pos + 4)
    }
}

/// Extract data: lines from an SSE event text.
/// Multiple `data:` lines are joined with `\n` per the SSE spec.
///
/// # Examples
///
/// ```
/// use acp_bridge::sse::extract_data_lines;
///
/// assert_eq!(extract_data_lines("data: a\ndata: b\n\n"), vec!["a\nb".to_string()]);
/// assert!(extract_data_lines(": keepalive\n\n").is_empty());
/// ```
pub fn extract_data_lines(event_text: &str) -> Vec<String> {
    let mut data_parts: Vec<String> = Vec::new();

    for line in event_text.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(data) = line.strip_prefix("data:") {
            let data = data.strip_prefix(' ').unwrap_or(data);
            data_parts.push(data.to_string());
        }
    }

    if data_parts.is_empty() {
        vec![]
    } else {
        vec![data_parts.join("\n")]
    }
}

/// Extract the session ID from a JSON-RPC message's params
///
/// # Examples
///
/// ```
/// use acp_bridge::sse::extract_session_id;
/// use serde_json::json;
///
/// let msg = json!({"method": "session/prompt", "params": {"sessionId": "s1"}});
/// assert_eq!(extract_session_id(&msg), Some("s1".to_string()));
/// assert_eq!(extract_session_id(&json!({"params": {}})), None);
/// ```
pub fn extract_session_id(msg: &Value) -> Option<String> {
    msg.get("params")
        .and_then(|p| p.get("sessionId"))
        .and_then(|v| v.as_str())
        .map(String::from)
}

/// Normalize the endpoint URL to include the /acp path
///
/// # Examples
///
/// ```
/// use acp_bridge::sse::normalize_endpoint;
///
/// assert_eq!(normalize_endpoint("http://localhost:3000"), "http://localhost:3000/acp");
/// assert_eq!(normalize_endpoint("http://localhost:3000/acp"), "http://localhost:3000/acp");
/// ```
pub fn normalize_endpoint(url: &str) -> String {
    let trimmed = url.trim_end_matches('/');
    if trimmed.ends_with("/acp") {
        trimmed.to_string()
    } else {
        format!("{}/acp", trimmed)
    }
}

#[cfg(test)]
mod tests;
