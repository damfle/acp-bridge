//! End-to-end test: all three telemetry signals — traces, metrics, and
//! logs — are exported via OTLP/HTTP when `--otlp-endpoint` is set.
//!
//! A mock OTLP collector records the path of every POST it receives; the
//! real `acp-bridge` binary is driven through a WebSocket echo server and
//! exits on stdin EOF, which flushes the exporters before exit.

mod common;

use common::{INITIALIZE, TIMEOUT, spawn_echo_server};
use std::net::{Ipv4Addr, SocketAddr};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

/// A mock OTLP/HTTP collector: records the request line of every request it
/// receives and answers `200 OK` with an empty protobuf body.
struct Collector {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Collector {
    async fn start() -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let recorded = recorded.clone();
                tokio::spawn(async move {
                    if let Some(request_line) = read_request(&mut socket).await {
                        recorded.lock().unwrap().push(request_line);
                    }
                    let _ = socket
                        .write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-type: application/x-protobuf\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                        )
                        .await;
                });
            }
        });
        Self { addr, requests }
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

/// Read one HTTP request and return its request line, consuming the body.
async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => return None,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            }
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or_default().to_string();
    let content_length = lines
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
        }
    }
    Some(request_line)
}

#[tokio::test(flavor = "multi_thread")]
async fn binary_exports_traces_metrics_and_logs_via_otlp() {
    let collector = Collector::start().await;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind");
    let (ws_addr, mut seen) = spawn_echo_server(listener, |stream| async move { Some(stream) });

    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_acp-bridge"))
        .arg("--url")
        .arg(format!("ws://{ws_addr}/acp"))
        .arg("--otlp-endpoint")
        .arg(format!("http://{}", collector.addr))
        .arg("--log-file")
        .arg("stderr")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn acp-bridge");

    let mut stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");

    // One forwarded message produces spans (traces) and counter increments
    // (metrics); the startup/shutdown info! events produce logs.
    stdin
        .write_all(format!("{INITIALIZE}\n").as_bytes())
        .await
        .expect("write to bridge stdin");
    let received = match tokio::time::timeout(TIMEOUT, seen.recv()).await {
        Ok(Some(received)) => received,
        other => {
            // Nothing was forwarded: dump the child's stderr to diagnose why.
            drop(stdin);
            let _ = child.kill().await;
            let _ = child.wait().await;
            let mut stderr_text = String::new();
            let _ = stderr.read_to_string(&mut stderr_text).await;
            panic!("server saw nothing ({other:?}); child stderr: {stderr_text}");
        }
    };
    assert_eq!(received, INITIALIZE);
    let mut lines = BufReader::new(stdout).lines();
    tokio::time::timeout(TIMEOUT, lines.next_line())
        .await
        .expect("no echo on the binary's stdout")
        .expect("stdout I/O error")
        .expect("stdout EOF");

    // stdin EOF: the binary flushes the exporters during shutdown, then exits.
    drop(stdin);
    let status = tokio::time::timeout(TIMEOUT, child.wait())
        .await
        .expect("binary did not exit on stdin EOF")
        .expect("wait failed");
    let mut stderr_text = String::new();
    let _ = stderr.read_to_string(&mut stderr_text).await;
    assert!(
        status.success(),
        "expected a clean exit, got {status}; stderr: {stderr_text}"
    );

    // Allow a moment for the export POSTs to land, then assert all three
    // signals arrived at the collector.
    let mut requests = Vec::new();
    for _ in 0..50 {
        requests = collector.requests();
        if ["/v1/traces", "/v1/metrics", "/v1/logs"]
            .iter()
            .all(|signal| requests.iter().any(|r| r.contains(signal)))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    for signal in ["/v1/traces", "/v1/metrics", "/v1/logs"] {
        assert!(
            requests.iter().any(|r| r.contains(signal)),
            "missing OTLP export for {signal}; collector saw {requests:?}; child stderr: {stderr_text}"
        );
    }
}
