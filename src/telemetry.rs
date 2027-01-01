//! Shared telemetry setup: structured JSON logs plus OpenTelemetry traces,
//! metrics, and logs.
//!
//! Local logs are JSON, one event per line, written to a log file (the
//! default) or to stderr — never to stdout, which is the ACP protocol
//! channel. When an OTLP endpoint is configured, traces, metrics, and logs
//! are all exported over OTLP/HTTP (to `<endpoint>/v1/traces`,
//! `<endpoint>/v1/metrics`, and `<endpoint>/v1/logs`); without one no
//! exporter is installed and telemetry stays local (the metric instruments
//! become no-ops). Endpoints may be `http://` or `https://`; HTTPS is
//! verified against the OS trust store (reqwest's rustls backend uses
//! rustls-platform-verifier).

use crate::error::Result;
use opentelemetry::metrics::Counter;
use opentelemetry::trace::TracerProvider;
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_otlp::{LogExporter, MetricExporter, SpanExporter, WithExportConfig};
use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider};
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::SdkTracerProvider;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Registry};

/// The global tracer provider, set when OTLP export is enabled.
static TRACER_PROVIDER: OnceLock<SdkTracerProvider> = OnceLock::new();
/// The global meter provider, set when OTLP export is enabled.
static METER_PROVIDER: OnceLock<SdkMeterProvider> = OnceLock::new();
/// The logger provider behind the tracing → OTel logs bridge.
static LOGGER_PROVIDER: OnceLock<SdkLoggerProvider> = OnceLock::new();

/// Open (creating if needed) the log file for appending, creating parent dirs
fn open_log_file(path: &str) -> std::io::Result<std::fs::File> {
    let path = Path::new(path);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
}

/// Thread-safe writer over a shared log file
#[derive(Clone)]
struct SharedFileWriter(Arc<Mutex<std::fs::File>>);

impl Write for SharedFileWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .map_err(|_| std::io::Error::other("log file lock poisoned"))?
            .write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0
            .lock()
            .map_err(|_| std::io::Error::other("log file lock poisoned"))?
            .flush()
    }
}

/// Log destination: stderr or the shared log file
#[derive(Clone)]
enum LogWriter {
    Stderr,
    File(SharedFileWriter),
}

impl Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Stderr => std::io::stderr().write(buf),
            Self::File(f) => f.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Stderr => std::io::stderr().flush(),
            Self::File(f) => f.flush(),
        }
    }
}

/// Initialize telemetry: JSON logs plus optional OTLP/HTTP export of traces,
/// metrics, and logs.
///
/// `log_file == "stderr"` logs to stderr; otherwise the file at `log_file` is
/// opened (creating parent dirs), falling back to stderr if that fails.
/// `otlp_endpoint` enables OTLP/HTTP export of traces to
/// `<endpoint>/v1/traces`, metrics to `<endpoint>/v1/metrics`, and logs
/// (tracing events, bridged via `opentelemetry-appender-tracing`) to
/// `<endpoint>/v1/logs`; `None` keeps telemetry local. The endpoint may be
/// `http://` or `https://` — HTTPS is verified against the OS trust store.
///
/// # Errors
///
/// Returns an error if `otlp_endpoint` is set but an exporter cannot be built.
///
/// # Examples
///
/// ```
/// # fn main() -> acp_bridge::Result<()> {
/// acp_bridge::telemetry::init("stderr", "info", None)?;
/// acp_bridge::telemetry::shutdown();
/// # Ok(())
/// # }
/// ```
pub fn init(log_file: &str, log_level: &str, otlp_endpoint: Option<&str>) -> Result<()> {
    // The filter is built from the configured level only. RUST_LOG is
    // deliberately not read: it would override --log-level / ACP_LOG_LEVEL
    // (and an empty RUST_LOG, which some build environments set, would mute
    // everything), breaking the documented CLI > env > file precedence.
    let filter = EnvFilter::new(log_level);

    let mut open_err: Option<(String, std::io::Error)> = None;
    let writer = if log_file == "stderr" {
        LogWriter::Stderr
    } else {
        match open_log_file(log_file) {
            Ok(file) => LogWriter::File(SharedFileWriter(Arc::new(Mutex::new(file)))),
            Err(e) => {
                open_err = Some((log_file.to_string(), e));
                LogWriter::Stderr
            }
        }
    };
    let fmt_layer = tracing_subscriber::fmt::layer()
        .with_writer(move || writer.clone())
        .json();

    let (otel_traces, otel_logs) = match otlp_endpoint {
        Some(endpoint) => {
            let endpoint = endpoint.trim_end_matches('/');
            let span_exporter = SpanExporter::builder()
                .with_http()
                .with_endpoint(format!("{endpoint}/v1/traces"))
                .build()?;
            let tracer_provider = SdkTracerProvider::builder()
                .with_batch_exporter(span_exporter)
                .build();
            opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());
            let _ = TRACER_PROVIDER.set(tracer_provider.clone());

            let metric_exporter = MetricExporter::builder()
                .with_http()
                .with_endpoint(format!("{endpoint}/v1/metrics"))
                .build()?;
            let meter_provider = SdkMeterProvider::builder()
                .with_reader(PeriodicReader::builder(metric_exporter).build())
                .build();
            opentelemetry::global::set_meter_provider(meter_provider.clone());
            let _ = METER_PROVIDER.set(meter_provider);

            let log_exporter = LogExporter::builder()
                .with_http()
                .with_endpoint(format!("{endpoint}/v1/logs"))
                .build()?;
            let logger_provider = SdkLoggerProvider::builder()
                .with_batch_exporter(log_exporter)
                .build();
            let _ = LOGGER_PROVIDER.set(logger_provider.clone());

            (
                Some(
                    tracing_opentelemetry::layer()
                        .with_tracer(tracer_provider.tracer("acp-bridge")),
                ),
                Some(OpenTelemetryTracingBridge::new(&logger_provider)),
            )
        }
        None => (None, None),
    };

    Registry::default()
        .with(filter)
        .with(fmt_layer)
        .with(otel_traces)
        .with(otel_logs)
        .init();

    if let Some((path, e)) = open_err {
        tracing::error!(error = %e, log_file = %path, "Failed to open log file — falling back to stderr");
    }
    Ok(())
}

/// Flush and shut down telemetry exporters. Call on SIGTERM and before exit.
///
/// # Examples
///
/// ```
/// acp_bridge::telemetry::shutdown();
/// ```
pub fn shutdown() {
    if let Some(provider) = TRACER_PROVIDER.get() {
        let _ = provider.shutdown();
    }
    if let Some(provider) = METER_PROVIDER.get() {
        let _ = provider.shutdown();
    }
    if let Some(provider) = LOGGER_PROVIDER.get() {
        let _ = provider.shutdown();
    }
}

/// Get or create a counter instrument on the global meter.
///
/// Without an OTLP endpoint the global meter is a no-op, so recording is free.
fn counter(
    cell: &'static OnceLock<Counter<u64>>,
    name: &'static str,
    description: &'static str,
) -> &'static Counter<u64> {
    cell.get_or_init(|| {
        opentelemetry::global::meter("acp-bridge")
            .u64_counter(name)
            .with_description(description)
            .build()
    })
}

static MESSAGES_TO_SERVER: OnceLock<Counter<u64>> = OnceLock::new();
static MESSAGES_TO_CLIENT: OnceLock<Counter<u64>> = OnceLock::new();
static ERRORS: OnceLock<Counter<u64>> = OnceLock::new();

/// Record one ACP message forwarded from the client (stdio) to the server
/// (WebSocket).
pub(crate) fn count_to_server() {
    counter(
        &MESSAGES_TO_SERVER,
        "acp.bridge.messages.to_server",
        "ACP messages forwarded from stdio to the WebSocket server",
    )
    .add(1, &[]);
}

/// Record one ACP message forwarded from the server (WebSocket) to the
/// client (stdio).
pub(crate) fn count_to_client() {
    counter(
        &MESSAGES_TO_CLIENT,
        "acp.bridge.messages.to_client",
        "ACP messages forwarded from the WebSocket server to stdio",
    )
    .add(1, &[]);
}

/// Record a bridge error (unparseable message, I/O or WebSocket failure).
pub(crate) fn count_error() {
    counter(
        &ERRORS,
        "acp.bridge.errors",
        "Bridge errors (unparseable messages, I/O and WebSocket failures)",
    )
    .add(1, &[]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_log_file_creates_parent_dirs() {
        let dir = std::env::temp_dir().join(format!("acp-log-test-{}", std::process::id()));
        let log_path = dir.join("subdir").join("test.log");
        let path_str = log_path.to_str().unwrap().to_string();

        let result = open_log_file(&path_str);
        assert!(result.is_ok());
        assert!(log_path.exists());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn counters_are_noops_without_a_meter_provider() {
        // No OTLP endpoint was configured in the test process: recording must
        // not panic and must not require any exporter.
        count_to_server();
        count_to_client();
        count_error();
    }
}
