//! Shared telemetry setup: structured JSON logs plus OpenTelemetry traces.
//!
//! Logs are JSON, one event per line, written to a log file (the default) or
//! to stderr — never to stdout, which is the ACP protocol channel. Traces are
//! exported over OTLP/HTTP when an endpoint is configured; without one no
//! exporter is installed and spans stay local. Outgoing HTTP calls carry the
//! current span's W3C `traceparent` via the crate-internal `inject_trace_context`.

use crate::error::Result;
use opentelemetry::propagation::{Injector, TextMapPropagator};
use opentelemetry::trace::TracerProvider;
use opentelemetry_otlp::{SpanExporter, WithExportConfig};
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::SdkTracerProvider;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Registry};

/// The global tracer provider, set when OTLP export is enabled.
static TRACER_PROVIDER: OnceLock<SdkTracerProvider> = OnceLock::new();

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

/// Initialize telemetry: JSON logs plus optional OTLP/HTTP trace export.
///
/// `log_file == "stderr"` logs to stderr; otherwise the file at `log_file` is
/// opened (creating parent dirs), falling back to stderr if that fails.
/// `otlp_endpoint` enables OTLP/HTTP trace export to `<endpoint>/v1/traces`;
/// `None` keeps traces local.
///
/// # Errors
///
/// Returns an error if `otlp_endpoint` is set but the exporter cannot be built.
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
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(log_level));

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

    let otel_layer = match otlp_endpoint {
        Some(endpoint) => {
            let exporter = SpanExporter::builder()
                .with_http()
                .with_endpoint(format!("{}/v1/traces", endpoint.trim_end_matches('/')))
                .build()?;
            let provider = SdkTracerProvider::builder()
                .with_batch_exporter(exporter)
                .build();
            opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());
            let _ = TRACER_PROVIDER.set(provider.clone());
            Some(tracing_opentelemetry::layer().with_tracer(provider.tracer("acp-bridge")))
        }
        None => None,
    };

    Registry::default()
        .with(filter)
        .with(fmt_layer)
        .with(otel_layer)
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
}

/// Inject the current span's W3C `traceparent`/`tracestate` into HTTP headers.
///
/// No-op when there is no active span context (e.g. tracing is disabled).
pub(crate) fn inject_trace_context(headers: &mut reqwest::header::HeaderMap) {
    struct Carrier<'a>(&'a mut reqwest::header::HeaderMap);

    impl Injector for Carrier<'_> {
        fn set(&mut self, key: &str, value: String) {
            if let (Ok(name), Ok(val)) = (
                reqwest::header::HeaderName::from_bytes(key.as_bytes()),
                reqwest::header::HeaderValue::from_str(&value),
            ) {
                self.0.insert(name, val);
            }
        }
    }

    TraceContextPropagator::new()
        .inject_context(&tracing::Span::current().context(), &mut Carrier(headers));
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::Registry;

    #[test]
    fn test_open_log_file_creates_parent_dirs() {
        let dir = std::env::temp_dir().join(format!("acp-log-test-{}", std::process::id()));
        let log_path = dir.join("subdir").join("test.log");
        let path_str = log_path.to_str().unwrap().to_string();

        let result = open_log_file(&path_str);
        assert!(result.is_ok());
        assert!(log_path.exists());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_inject_trace_context_noop_without_span() {
        let mut headers = reqwest::header::HeaderMap::new();
        inject_trace_context(&mut headers);
        assert!(headers.get("traceparent").is_none());
    }

    #[test]
    fn test_inject_trace_context_adds_traceparent_for_active_span() {
        let provider = SdkTracerProvider::builder().build();
        let tracer = provider.tracer("test");
        let layer = tracing_opentelemetry::layer().with_tracer(tracer);
        let subscriber = Registry::default().with(layer);

        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("test-op");
            let _guard = span.enter();

            let mut headers = reqwest::header::HeaderMap::new();
            inject_trace_context(&mut headers);

            let traceparent = headers
                .get("traceparent")
                .and_then(|v| v.to_str().ok())
                .map(String::from);
            let traceparent = traceparent.expect("traceparent header must be injected");
            assert!(traceparent.starts_with("00-"), "got {traceparent}");
            assert!(traceparent.ends_with("-01"), "got {traceparent}");
            assert!(
                !traceparent.contains("00000000000000000000000000000000"),
                "span id must be non-zero: {traceparent}"
            );
        });
    }
}
