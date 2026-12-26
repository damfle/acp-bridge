//! Health and metrics HTTP server on a dedicated port.
//!
//! Endpoints:
//! - `GET /healthz`   — liveness (always 200 while the process is up)
//! - `GET /readyz`    — readiness (200 once the initialize handshake succeeded)
//! - `GET /startupz`  — startup (200 once the bridge finished initializing)
//! - `GET /metrics`   — Prometheus metrics

use crate::error::Result;
use metrics_exporter_prometheus::PrometheusBuilder;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tracing::{debug, info};

/// Shared health state: startup and readiness flags
///
/// # Examples
///
/// ```
/// use acp_bridge::server::HealthState;
///
/// let health = HealthState::new();
/// assert!(!health.is_started());
/// assert!(!health.is_ready());
/// health.set_started();
/// health.set_ready();
/// assert!(health.is_started());
/// assert!(health.is_ready());
/// ```
#[derive(Clone)]
pub struct HealthState {
    /// Whether startup has completed (server bound, state built)
    started: Arc<AtomicBool>,
    /// Whether the backend is reachable (set after a successful initialize)
    ready: Arc<AtomicBool>,
}

impl HealthState {
    /// Create a new health state (not started, not ready)
    pub fn new() -> Self {
        Self {
            started: Arc::new(AtomicBool::new(false)),
            ready: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Mark startup as complete
    pub fn set_started(&self) {
        self.started.store(true, Ordering::SeqCst);
    }

    /// Mark the bridge as ready (backend reachable)
    pub fn set_ready(&self) {
        self.ready.store(true, Ordering::SeqCst);
    }

    /// Whether startup has completed
    pub fn is_started(&self) -> bool {
        self.started.load(Ordering::SeqCst)
    }

    /// Whether the bridge is ready
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::SeqCst)
    }
}

impl Default for HealthState {
    fn default() -> Self {
        Self::new()
    }
}

/// Install the Prometheus metrics exporter and return the metrics handler
///
/// # Errors
///
/// Returns an error if the global recorder is already installed or fails.
///
/// # Examples
///
/// ```no_run
/// # fn main() -> acp_bridge::Result<()> {
/// let handle = acp_bridge::server::install_metrics()?;
/// assert!(!handle.render().is_empty());
/// # Ok(())
/// # }
/// ```
pub fn install_metrics() -> Result<metrics_exporter_prometheus::PrometheusHandle> {
    let handle = PrometheusBuilder::new().install_recorder()?;

    // Application-specific metrics
    metrics::describe_counter!(
        "acp_messages_processed_total",
        "Total number of ACP messages processed from clients (any transport)"
    );
    metrics::describe_histogram!(
        "acp_post_latency_seconds",
        "Latency of POST requests to the ACP backend in seconds"
    );
    metrics::describe_gauge!(
        "acp_open_sse_streams",
        "Number of currently open SSE streams"
    );
    metrics::describe_counter!(
        "acp_sse_events_received_total",
        "Total number of SSE events received from the backend"
    );
    metrics::describe_counter!(
        "acp_errors_total",
        "Total number of errors by operation (parse, initialize, post, sse_open)"
    );
    metrics::describe_counter!(
        "acp_http_requests_total",
        "Total number of health/metrics HTTP requests by endpoint and status"
    );
    metrics::describe_gauge!(
        "acp_ws_connections",
        "Number of currently open WebSocket bridge connections"
    );
    metrics::describe_gauge!(
        "acp_agent_processes",
        "Number of currently running agent processes (http bridge mode)"
    );
    metrics::describe_counter!(
        "acp_http_inbound_requests_total",
        "Total number of inbound HTTP/SSE requests by method (http bridge mode)"
    );
    metrics::describe_counter!(
        "acp_sse_events_sent_total",
        "Total number of SSE events sent to clients (http bridge mode)"
    );

    Ok(handle)
}

/// Run the health/metrics HTTP server on an already-bound listener
///
/// Serves until the listener fails; each connection is handled in its own
/// task with a span and a request counter.
///
/// # Errors
///
/// Returns an error if accepting a connection fails.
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
/// use acp_bridge::server::{HealthState, run_server};
/// use tokio::net::TcpListener;
///
/// let listener = TcpListener::bind("127.0.0.1:0").await?;
/// let addr = listener.local_addr()?;
/// let server = tokio::spawn(run_server(listener, HealthState::new(), None));
///
/// let resp = reqwest::Client::new()
///     .get(format!("http://{addr}/healthz"))
///     .send()
///     .await?;
/// assert_eq!(resp.status(), 200);
/// server.abort();
/// # Ok(())
/// # }
/// ```
pub async fn run_server(
    listener: TcpListener,
    health: HealthState,
    metrics_handle: Option<metrics_exporter_prometheus::PrometheusHandle>,
) -> Result<()> {
    let addr = listener.local_addr()?;
    info!(%addr, "Health/metrics server listening");

    loop {
        let (socket, peer) = listener.accept().await?;
        let health = health.clone();
        let metrics_handle = metrics_handle.clone();

        tokio::spawn(async move {
            if let Err(e) = handle_connection(socket, peer, health, metrics_handle).await {
                debug!(peer = %peer, error = %e, "Connection handler error");
            }
        });
    }
}

/// Handle one health/metrics HTTP connection: read the request, respond, close
#[tracing::instrument(name = "server.handle_connection", skip_all)]
async fn handle_connection(
    mut socket: TcpStream,
    peer: std::net::SocketAddr,
    health: HealthState,
    metrics_handle: Option<metrics_exporter_prometheus::PrometheusHandle>,
) -> std::io::Result<()> {
    debug!(%peer, "Accepted health/metrics connection");
    let mut buf = [0u8; 4096];
    let n = match socket.read(&mut buf).await {
        Ok(0) => return Ok(()),
        Ok(n) => n,
        Err(e) => return Err(e),
    };

    let request = String::from_utf8_lossy(&buf[..n]).into_owned();
    let path = request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/")
        .to_string();

    let endpoint_label = match path.as_str() {
        "/healthz" | "/readyz" | "/startupz" | "/metrics" => path[1..].to_string(),
        _ => "other".to_string(),
    };

    let (status, body, content_type): (&str, String, &str) = match path.as_str() {
        "/healthz" => ("200 OK", "ok\n".to_string(), "text/plain"),
        "/startupz" => {
            if health.is_started() {
                ("200 OK", "ok\n".to_string(), "text/plain")
            } else {
                (
                    "503 Service Unavailable",
                    "not started\n".to_string(),
                    "text/plain",
                )
            }
        }
        "/readyz" => {
            if health.is_ready() {
                ("200 OK", "ok\n".to_string(), "text/plain")
            } else {
                (
                    "503 Service Unavailable",
                    "not ready\n".to_string(),
                    "text/plain",
                )
            }
        }
        "/metrics" => match &metrics_handle {
            Some(h) => (
                "200 OK",
                h.render(),
                "text/plain; version=0.0.4; charset=utf-8",
            ),
            None => (
                "404 Not Found",
                "metrics disabled\n".to_string(),
                "text/plain",
            ),
        },
        _ => ("404 Not Found", "not found\n".to_string(), "text/plain"),
    };

    let status_label = status.split_whitespace().next().unwrap_or("unknown");
    metrics::counter!("acp_http_requests_total", "endpoint" => endpoint_label, "status" => status_label)
        .increment(1);

    let response = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        status,
        content_type,
        body.len(),
        body
    );

    socket.write_all(response.as_bytes()).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::OnceLock;

    #[test]
    fn test_health_state_initially_not_started_not_ready() {
        let h = HealthState::new();
        assert!(!h.is_started());
        assert!(!h.is_ready());
    }

    #[test]
    fn test_health_state_set_started() {
        let h = HealthState::new();
        h.set_started();
        assert!(h.is_started());
        assert!(!h.is_ready());
    }

    #[test]
    fn test_health_state_set_ready() {
        let h = HealthState::new();
        h.set_ready();
        assert!(h.is_ready());
    }

    #[test]
    fn test_health_state_clone_shares_state() {
        let h = HealthState::new();
        let h2 = h.clone();
        h.set_started();
        h.set_ready();
        assert!(h2.is_started());
        assert!(h2.is_ready());
    }

    #[tokio::test]
    async fn test_health_endpoints_reflect_state() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let health = HealthState::new();
        let server = tokio::spawn(run_server(listener, health.clone(), None));

        let client = reqwest::Client::new();
        let get = |path: &str| {
            let client = client.clone();
            let url = format!("http://{addr}{path}");
            async move { client.get(url).send().await.unwrap().status() }
        };

        // Liveness never checks dependencies
        assert_eq!(get("/healthz").await, 200);
        // Startup/readiness gate on internal state
        assert_eq!(get("/startupz").await, 503);
        assert_eq!(get("/readyz").await, 503);
        health.set_started();
        assert_eq!(get("/startupz").await, 200);
        assert_eq!(get("/readyz").await, 503);
        health.set_ready();
        assert_eq!(get("/readyz").await, 200);
        // Unknown path
        assert_eq!(get("/nope").await, 404);
        // Metrics disabled without a handle
        assert_eq!(get("/metrics").await, 404);

        server.abort();
    }

    #[tokio::test]
    async fn test_metrics_endpoint_renders_recorded_requests() {
        static HANDLE: OnceLock<metrics_exporter_prometheus::PrometheusHandle> = OnceLock::new();
        let handle = HANDLE.get_or_init(|| install_metrics().unwrap());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(run_server(
            listener,
            HealthState::new(),
            Some(handle.clone()),
        ));

        let client = reqwest::Client::new();
        let resp = client
            .get(format!("http://{addr}/healthz"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        let body = client
            .get(format!("http://{addr}/metrics"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(
            body.contains("acp_http_requests_total"),
            "metrics output must contain the request counter:\n{body}"
        );

        server.abort();
    }
}
