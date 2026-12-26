//! HTTP/SSE server bridge mode: the bridge exposes the same ACP HTTP/SSE
//! endpoint contract a native ACP backend exposes, but relays every message to
//! a locally spawned ACP agent process speaking NDJSON over stdio.
//!
//! This is the mirror image of the `stdio`/`websocket` modes (which put the
//! bridge in front of an HTTP/SSE backend): here clients — editors that
//! speak the ACP HTTP/SSE transport, other acp-bridge instances,
//! web front-ends — connect with `POST`/`GET`/`DELETE` on `/acp`, and each
//! connection owns one agent process for its lifetime.
//!
//! Wire contract (identical to what the stdio/WebSocket modes expect from a
//! backend, so they can connect to this endpoint directly):
//!
//! - `POST /acp` with an `initialize` request and no `acp-connection-id`
//!   header: spawns the agent, forwards the request over stdin, waits for
//!   the matching response, and answers `200` with the JSON body plus a
//!   generated `acp-connection-id` header.
//! - `POST /acp` with `acp-connection-id`: forwards the message verbatim to
//!   the agent's stdin, answers `202 Accepted` (replies arrive on SSE).
//! - `GET /acp` with `acp-connection-id` (optionally `acp-session-id`):
//!   opens an SSE stream of agent messages — connection-level streams see
//!   everything, session-level streams only messages routed to that session.
//!   Messages published before the stream attached are delivered from a
//!   per-sink backlog.
//! - `DELETE /acp` with `acp-connection-id`: kills the agent, ends all
//!   streams, answers `202`.
//!
//! TLS is not offered on this listener; front it with a TLS terminator or
//! keep it loopback-only (matching the health/metrics server policy).

mod agent;
mod sinks;

use crate::bridge::is_initialize_request;
use crate::config::HttpConfig;
use crate::error::{Error, Result};
use crate::server::HealthState;
use crate::sse::{HEADER_CONNECTION_ID, HEADER_SESSION_ID};
use agent::{Agent, AgentSpec, Attach};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::{Frame, Incoming};
use hyper::header::{CONTENT_TYPE, HeaderValue};
use hyper::{HeaderMap, Method, Request, Response, StatusCode};
use serde_json::Value;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tracing::{debug, error};

/// HTTP response body type
type Body = http_body_util::combinators::BoxBody<Bytes, std::io::Error>;

/// How long to wait for the agent's `initialize` response
const INIT_TIMEOUT: Duration = Duration::from_secs(30);
/// Largest accepted request body
const MAX_BODY: usize = 16 * 1024 * 1024;

/// Registry of live agent connections by generated connection ID
#[derive(Default)]
struct Registry {
    conns: Mutex<HashMap<String, Arc<Agent>>>,
    next_id: AtomicU64,
}

impl Registry {
    /// Register a fresh agent, returning its generated connection ID
    async fn insert(&self, agent: Arc<Agent>) -> String {
        let id = format!(
            "bridge-{}-{}",
            std::process::id(),
            self.next_id.fetch_add(1, Ordering::Relaxed)
        );
        self.conns.lock().await.insert(id.clone(), agent);
        id
    }

    async fn get(&self, id: &str) -> Option<Arc<Agent>> {
        self.conns.lock().await.get(id).cloned()
    }

    async fn remove(&self, id: &str) -> Option<Arc<Agent>> {
        self.conns.lock().await.remove(id)
    }

    /// Kill every agent (server shutdown)
    async fn close_all(&self) {
        let all: Vec<Arc<Agent>> = self.conns.lock().await.drain().map(|(_, a)| a).collect();
        for agent in all {
            agent.kill().await;
        }
    }
}

/// Shared server context
struct HttpServer {
    spec: AgentSpec,
    registry: Registry,
    health: HealthState,
}

/// Run the HTTP/SSE bridge server on an already-bound listener until the
/// accept loop fails.
///
/// # Errors
///
/// Returns an error if accepting a connection fails.
///
/// # Examples
///
/// ```no_run
/// # fn main() -> acp_bridge::Result<()> {
/// # let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
/// # rt.block_on(run())?;
/// # Ok(())
/// # }
/// # async fn run() -> acp_bridge::Result<()> {
/// use acp_bridge::config::HttpConfig;
/// use acp_bridge::http::run_http_server;
/// use acp_bridge::server::HealthState;
/// use tokio::net::TcpListener;
///
/// let listener = TcpListener::bind("127.0.0.1:8080").await?;
/// let cfg = HttpConfig {
///     listen: "127.0.0.1:8080".to_string(),
///     command: "my-acp-agent".to_string(),
///     args: vec!["--acp-stdio".to_string()],
/// };
/// run_http_server(listener, cfg, HealthState::new()).await
/// # }
/// ```
pub async fn run_http_server(
    listener: TcpListener,
    cfg: HttpConfig,
    health: HealthState,
) -> Result<()> {
    let server = Arc::new(HttpServer {
        spec: AgentSpec {
            command: cfg.command,
            args: cfg.args,
        },
        registry: Registry::default(),
        health,
    });
    debug!(addr = %listener.local_addr()?, "HTTP/SSE bridge listening");

    loop {
        let (socket, peer) = match listener.accept().await {
            Ok(pair) => pair,
            Err(e) => {
                error!(error = %e, "HTTP/SSE accept failed");
                server.registry.close_all().await;
                return Err(e.into());
            }
        };

        let server = server.clone();
        tokio::spawn(async move {
            let io = hyper_util::rt::TokioIo::new(socket);
            let service = hyper::service::service_fn(move |req| {
                let server = server.clone();
                async move { Ok::<_, std::io::Error>(handle(server, peer, req).await) }
            });
            if let Err(e) = hyper::server::conn::http1::Builder::new()
                .serve_connection(io, service)
                .await
            {
                debug!(%peer, error = %e, "HTTP/SSE connection ended");
            }
        });
    }
}

/// Route one request to its handler
#[tracing::instrument(
    name = "http.request",
    skip_all,
    fields(peer = %peer, method = %req.method(), path = %req.uri().path())
)]
async fn handle(
    server: Arc<HttpServer>,
    peer: SocketAddr,
    req: Request<Incoming>,
) -> Response<Body> {
    metrics::counter!(
        "acp_http_inbound_requests_total",
        "method" => req.method().as_str().to_string()
    )
    .increment(1);

    if req.uri().path() != "/acp" {
        return status(StatusCode::NOT_FOUND, "not found\n");
    }

    match req.method().clone() {
        Method::POST => post(server, req).await,
        Method::GET => get(server, req).await,
        Method::DELETE => delete(server, req).await,
        _ => status(StatusCode::METHOD_NOT_ALLOWED, "method not allowed\n"),
    }
}

/// POST /acp: `initialize` spawns an agent; other messages are forwarded
async fn post(server: Arc<HttpServer>, req: Request<Incoming>) -> Response<Body> {
    let (parts, body) = req.into_parts();
    let raw = match collect_body(body).await {
        Ok(raw) => raw,
        Err(resp) => return *resp,
    };
    let raw = raw.trim().to_string();
    if raw.is_empty() {
        return status(StatusCode::BAD_REQUEST, "empty request body\n");
    }
    let msg: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            metrics::counter!("acp_errors_total", "op" => "parse").increment(1);
            return status(StatusCode::BAD_REQUEST, &format!("invalid JSON-RPC: {e}\n"));
        }
    };
    metrics::counter!("acp_messages_processed_total").increment(1);

    match header_value(&parts.headers, HEADER_CONNECTION_ID) {
        // Continuing message: forward to the live agent.
        Some(id) => match server.registry.get(&id).await {
            Some(agent) => match agent.send(&raw).await {
                Ok(()) => status(StatusCode::ACCEPTED, ""),
                Err(e) => {
                    metrics::counter!("acp_errors_total", "op" => "agent_send").increment(1);
                    status(StatusCode::BAD_GATEWAY, &format!("{e}\n"))
                }
            },
            None => status(StatusCode::NOT_FOUND, "unknown acp-connection-id\n"),
        },
        // First message must be initialize.
        None => {
            if !is_initialize_request(&msg) {
                return status(
                    StatusCode::BAD_REQUEST,
                    "first POST must be an initialize request (no acp-connection-id header)\n",
                );
            }
            initialize(server, raw, msg).await
        }
    }
}

/// Handle `initialize`: spawn the agent, forward the request, and answer
/// with the agent's response plus a generated connection ID.
async fn initialize(server: Arc<HttpServer>, raw: String, msg: Value) -> Response<Body> {
    let init_id = msg.get("id").cloned().unwrap_or(Value::Null);
    let (agent, init_rx) = match agent::spawn(&server.spec, init_id) {
        Ok(pair) => pair,
        Err(e) => {
            error!(error = %e, "Failed to spawn agent");
            metrics::counter!("acp_errors_total", "op" => "agent_spawn").increment(1);
            return status(StatusCode::SERVICE_UNAVAILABLE, &format!("{e}\n"));
        }
    };
    metrics::gauge!("acp_agent_processes").increment(1.0);

    // Any failure path below must reap the agent and the metric.
    let outcome = async {
        agent.send(&raw).await?;
        let response = tokio::time::timeout(INIT_TIMEOUT, init_rx)
            .await
            .map_err(|_| {
                Error::io_other(&format!(
                    "agent did not answer initialize within {}s",
                    INIT_TIMEOUT.as_secs()
                ))
            })?
            .map_err(|_| Error::io_other("agent exited before answering initialize"))?;
        Ok::<String, crate::Error>(response)
    }
    .await;

    let response = match outcome {
        Ok(response) => response,
        Err(e) => {
            metrics::counter!("acp_errors_total", "op" => "initialize").increment(1);
            agent.kill().await;
            metrics::gauge!("acp_agent_processes").decrement(1.0);
            let code = if e.to_string().contains("within") {
                StatusCode::GATEWAY_TIMEOUT
            } else {
                StatusCode::BAD_GATEWAY
            };
            return status(code, &format!("{e}\n"));
        }
    };

    let conn_id = server.registry.insert(agent).await;
    server.health.set_ready();
    debug!(connection_id = %conn_id, "Agent connection established");

    let body = full_body(response);
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/json")
        .header(
            HEADER_CONNECTION_ID,
            HeaderValue::from_str(&conn_id).unwrap_or_else(|_| HeaderValue::from_static("x")),
        )
        .body(body)
        .unwrap_or_else(|_| empty_response())
}

/// GET /acp: attach an SSE stream (connection- or session-scoped)
async fn get(server: Arc<HttpServer>, req: Request<Incoming>) -> Response<Body> {
    let (parts, _body) = req.into_parts();
    let Some(conn_id) = header_value(&parts.headers, HEADER_CONNECTION_ID) else {
        return status(
            StatusCode::BAD_REQUEST,
            "GET requires an acp-connection-id header\n",
        );
    };
    let session_id = header_value(&parts.headers, HEADER_SESSION_ID);

    let Some(agent) = server.registry.get(&conn_id).await else {
        return status(StatusCode::NOT_FOUND, "unknown acp-connection-id\n");
    };
    match agent.attach(session_id.as_deref()).await {
        Attach::Stream(rx) => sse_response(rx),
        Attach::Dead => status(StatusCode::GONE, "agent connection is closed\n"),
        Attach::Busy => status(StatusCode::CONFLICT, "an SSE stream is already attached\n"),
    }
}

/// DELETE /acp: kill the agent and drop the connection
async fn delete(server: Arc<HttpServer>, req: Request<Incoming>) -> Response<Body> {
    let (parts, _body) = req.into_parts();
    match header_value(&parts.headers, HEADER_CONNECTION_ID) {
        Some(id) => match server.registry.remove(&id).await {
            Some(agent) => {
                agent.kill().await;
                metrics::gauge!("acp_agent_processes").decrement(1.0);
                status(StatusCode::ACCEPTED, "")
            }
            None => status(StatusCode::NOT_FOUND, "unknown acp-connection-id\n"),
        },
        None => status(
            StatusCode::BAD_REQUEST,
            "DELETE requires an acp-connection-id header\n",
        ),
    }
}

/// Read a header value as a String
fn header_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(String::from)
}

/// Build a completed body of the server's boxed type from in-memory bytes
fn full_body(data: impl Into<Bytes>) -> Body {
    // Full's error type is Infallible; lift it to the io::Error body type.
    BodyExt::boxed(BodyExt::map_err(
        Full::new(data.into()),
        |e: std::convert::Infallible| std::io::Error::other(e),
    ))
}

/// Build a plain-text response with the given status
fn status(code: StatusCode, text: &str) -> Response<Body> {
    Response::builder()
        .status(code)
        .header(CONTENT_TYPE, "text/plain")
        .body(full_body(text.to_string()))
        .unwrap_or_else(|_| empty_response())
}

/// Collect a request body into a String, rejecting oversize bodies
/// (error responses are boxed to keep the Result small)
async fn collect_body(body: Incoming) -> std::result::Result<String, Box<Response<Body>>> {
    let bytes = body
        .collect()
        .await
        .map_err(|e| {
            Box::new(status(
                StatusCode::BAD_REQUEST,
                &format!("failed to read body: {e}\n"),
            ))
        })?
        .to_bytes();
    if bytes.len() > MAX_BODY {
        return Err(Box::new(status(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request body too large\n",
        )));
    }
    String::from_utf8(bytes.into()).map_err(|_| {
        Box::new(status(
            StatusCode::BAD_REQUEST,
            "request body is not valid UTF-8\n",
        ))
    })
}

/// Build an SSE response streaming agent messages until the sink closes
fn sse_response(rx: tokio::sync::mpsc::UnboundedReceiver<String>) -> Response<Body> {
    let body = BodyExt::boxed(SseBody { rx });
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "text/event-stream")
        .header("cache-control", "no-cache")
        .body(body)
        .unwrap_or_else(|_| empty_response())
}

/// SSE body: turns a sink receiver into `data:` events until the sink closes
struct SseBody {
    rx: tokio::sync::mpsc::UnboundedReceiver<String>,
}

impl hyper::body::Body for SseBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<std::result::Result<Frame<Self::Data>, Self::Error>>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(msg)) => {
                metrics::counter!("acp_sse_events_sent_total").increment(1);
                // Multi-line safety: SSE allows several `data:` lines per event.
                let mut event = String::new();
                for line in msg.lines() {
                    event.push_str("data: ");
                    event.push_str(line);
                    event.push('\n');
                }
                event.push('\n');
                Poll::Ready(Some(Ok(Frame::data(Bytes::from(event)))))
            }
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

#[cfg(test)]
mod tests;

/// A response with an empty body of the server's boxed body type
fn empty_response() -> Response<Body> {
    Response::new(full_body(Bytes::new()))
}
