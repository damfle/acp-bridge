//! Backend-side I/O: POSTing client messages to the ACP HTTP endpoint,
//! handling the initialize handshake, reading SSE streams, and closing the
//! connection. All output is forwarded to the state's outbound channel.

use super::BridgeState;
use crate::error::{Error, Result};
use crate::sse::{HEADER_CONNECTION_ID, HEADER_SESSION_ID, read_sse_stream};
use crate::telemetry::inject_trace_context;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;
use std::sync::Arc;
use tracing::{debug, error, info, warn};

/// Handle the initialize request: POST it, forward the response to stdout,
/// and store the connection ID.
#[tracing::instrument(name = "bridge.initialize", skip_all)]
pub(crate) async fn handle_initialize(state: &Arc<BridgeState>, raw_msg: &str) -> Result<()> {
    debug!("Sending initialize request");

    let mut headers = header_map(&[
        ("content-type", "application/json"),
        ("accept", "application/json"),
    ]);
    inject_trace_context(&mut headers);

    let start = std::time::Instant::now();
    let response = state
        .http
        .post(&state.endpoint)
        .headers(headers)
        .body(raw_msg.to_string())
        .send()
        .await?;
    metrics::histogram!("acp_post_latency_seconds", "op" => "initialize")
        .record(start.elapsed().as_secs_f64());

    let status = response.status();
    debug!(status = %status, "Initialize response status");

    let conn_id = response
        .headers()
        .get(HEADER_CONNECTION_ID)
        .and_then(|v| v.to_str().ok())
        .map(String::from);

    let body = response.text().await?;
    debug!(body = %body, "Initialize response body");

    if !status.is_success() {
        error!(status = %status, body = %body, "Initialize failed");
        metrics::counter!("acp_errors_total", "op" => "initialize").increment(1);
        if !body.is_empty() {
            let _ = state.stdout_tx.send(body.clone());
        }
        return Err(Error::InitializeFailed { status, body });
    }

    if let Some(id) = &conn_id {
        debug!(connection_id = %id, "Received connection ID");
        state.set_connection_id(id.clone()).await;
    } else {
        warn!("No connection ID in initialize response headers");
    }

    // Both ACP v1 and v2 initialize responses carry the negotiated version at
    // result.protocolVersion; record and log it (1 = v1, 2 = v2 draft).
    if let Ok(parsed) = serde_json::from_str::<Value>(&body)
        && let Some(version) = parsed
            .pointer("/result/protocolVersion")
            .and_then(|v| v.as_u64())
            .and_then(|v| u16::try_from(v).ok())
    {
        state.set_negotiated_version(version).await;
        info!(
            protocol_version = version,
            "Negotiated ACP protocol version"
        );
    }

    // The initialize handshake succeeded: the backend dependency is reachable.
    state.health.set_ready();

    if !body.is_empty() {
        let _ = state.stdout_tx.send(body);
    }

    Ok(())
}

/// POST a message to the ACP HTTP endpoint
#[tracing::instrument(name = "bridge.post_message", skip_all, fields(session_id = ?session_id))]
pub(crate) async fn post_message(
    state: &Arc<BridgeState>,
    raw_msg: &str,
    session_id: Option<&str>,
) -> Result<()> {
    let conn_id = state.connection_id().await.ok_or(Error::NoConnectionId)?;

    let mut entries = vec![
        ("content-type", "application/json"),
        ("accept", "text/event-stream"),
        (HEADER_CONNECTION_ID, conn_id.as_str()),
    ];
    if let Some(sid) = session_id {
        entries.push((HEADER_SESSION_ID, sid));
    }
    let mut headers = header_map(&entries);
    inject_trace_context(&mut headers);

    let start = std::time::Instant::now();
    let response = state
        .http
        .post(&state.endpoint)
        .headers(headers)
        .body(raw_msg.to_string())
        .send()
        .await?;
    metrics::histogram!("acp_post_latency_seconds", "op" => "post")
        .record(start.elapsed().as_secs_f64());

    let status = response.status();
    debug!(status = %status, session_id = ?session_id, "POST response");

    if status.is_success() || status == reqwest::StatusCode::ACCEPTED {
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        if content_type.starts_with("text/event-stream") {
            let state_clone = state.clone();
            tokio::spawn(async move {
                let tx = state_clone.stdout_tx.clone();
                let gauge = metrics::gauge!("acp_open_sse_streams");
                gauge.increment(1.0);
                let result = read_sse_stream(response, move |line| {
                    metrics::counter!("acp_sse_events_received_total").increment(1);
                    let _ = tx.send(line);
                })
                .await;
                gauge.decrement(1.0);
                if let Err(e) = result {
                    debug!(error = %e, "SSE stream from POST ended");
                }
            });
        } else if status != reqwest::StatusCode::ACCEPTED {
            let body = response.text().await.unwrap_or_default();
            if !body.is_empty() {
                debug!(body = %body, "POST response body");
                let _ = state.stdout_tx.send(body);
            }
        }
    } else {
        let body = response.text().await.unwrap_or_default();
        error!(status = %status, body = %body, "POST failed");
        metrics::counter!("acp_errors_total", "op" => "post").increment(1);
        return Err(Error::PostFailed { status, body });
    }

    Ok(())
}

/// Send a DELETE request to close the backend connection (fire and forget)
pub(crate) async fn delete_connection(state: &Arc<BridgeState>, conn_id: String) {
    let url = state.endpoint.clone();
    let http = state.http.clone();
    tokio::spawn(async move {
        let mut headers = header_map(&[
            ("accept", "application/json"),
            (HEADER_CONNECTION_ID, conn_id.as_str()),
        ]);
        inject_trace_context(&mut headers);
        let _ = http.delete(&url).headers(headers).send().await;
    });
}

/// Spawn a task to read an SSE stream (GET request)
pub(crate) fn spawn_sse_stream(
    state: Arc<BridgeState>,
    session_id: Option<String>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(run_sse_stream(state, session_id))
}

/// Open and read an SSE stream (GET request), forwarding data lines to stdout
#[tracing::instrument(name = "bridge.sse_stream", skip_all)]
async fn run_sse_stream(state: Arc<BridgeState>, session_id: Option<String>) {
    let conn_id = match state.connection_id().await {
        Some(id) => id,
        None => {
            error!("Cannot open SSE stream: no connection ID");
            return;
        }
    };

    let mut entries = vec![
        ("accept", "text/event-stream"),
        (HEADER_CONNECTION_ID, conn_id.as_str()),
    ];
    if let Some(sid) = &session_id {
        entries.push((HEADER_SESSION_ID, sid));
    }
    let mut headers = header_map(&entries);
    inject_trace_context(&mut headers);

    let label = session_id
        .clone()
        .unwrap_or_else(|| "connection".to_string());
    debug!(scope = %label, "Opening SSE stream");

    let response = match state
        .http
        .get(&state.endpoint)
        .headers(headers)
        .send()
        .await
    {
        Ok(response) => response,
        Err(e) => {
            error!(scope = %label, error = %e, "Failed to open SSE stream");
            metrics::counter!("acp_errors_total", "op" => "sse_open").increment(1);
            return;
        }
    };

    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        warn!(scope = %label, status = %status, body = %body, "SSE stream failed");
        metrics::counter!("acp_errors_total", "op" => "sse_open").increment(1);
        return;
    }
    debug!(scope = %label, "SSE stream established");

    let gauge = metrics::gauge!("acp_open_sse_streams");
    gauge.increment(1.0);
    let tx = state.stdout_tx.clone();
    let result = read_sse_stream(response, move |line| {
        metrics::counter!("acp_sse_events_received_total").increment(1);
        let _ = tx.send(line);
    })
    .await;
    gauge.decrement(1.0);
    if let Err(e) = result {
        debug!(scope = %label, error = %e, "SSE stream ended");
    }
}

/// Build a header map from string pairs (invalid pairs are skipped)
fn header_map(entries: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (key, value) in entries {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(key.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            map.insert(name, val);
        }
    }
    map
}
