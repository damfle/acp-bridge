//! The local ACP agent process: spawned per HTTP/SSE connection, spoken to
//! over NDJSON stdin/stdout, with a dispatcher that routes its messages to
//! the connection's SSE fan-out.

use super::sinks::{Fanout, route_session_id};
use crate::error::{Error, Result};
use serde_json::Value;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex, oneshot};
use tracing::{debug, warn};

/// Specification of the agent command line (`http` bridge mode)
pub(crate) struct AgentSpec {
    /// Executable to spawn
    pub(crate) command: String,
    /// Arguments passed to the executable
    pub(crate) args: Vec<String>,
}

/// One running agent process plus its outbound SSE fan-out
#[derive(Debug)]
pub(crate) struct Agent {
    /// Locked stdin: one client message writes one NDJSON line, atomically
    stdin: Mutex<ChildStdin>,
    /// The child handle, taken on kill (also killed on drop)
    child: Mutex<Option<Child>>,
    /// Set once the agent's stdout hit EOF, it was killed, or a send failed
    dead: AtomicBool,
    /// SSE fan-out for everything the agent writes beyond the initialize
    /// response
    pub(crate) fanout: Mutex<Fanout>,
}

impl Agent {
    /// Whether the agent process is gone (or its pipes are broken)
    pub(crate) fn is_dead(&self) -> bool {
        self.dead.load(Ordering::SeqCst)
    }

    /// Forward one client message (raw JSON line) to the agent's stdin
    pub(crate) async fn send(&self, line: &str) -> Result<()> {
        if self.is_dead() {
            return Err(Error::io_other("agent process is gone"));
        }
        let result = async {
            let mut stdin = self.stdin.lock().await;
            stdin.write_all(line.as_bytes()).await?;
            stdin.write_all(b"\n").await?;
            stdin.flush().await?;
            Ok::<(), Error>(())
        }
        .await;
        if result.is_err() {
            self.mark_dead().await;
        }
        result
    }

    /// Kill the agent process and end all streams
    pub(crate) async fn kill(&self) {
        if let Some(mut child) = self.child.lock().await.take() {
            let _ = child.start_kill();
        }
        self.mark_dead().await;
    }

    /// Attach an SSE stream to the connection sink (`session_id = None`) or a
    /// session sink; see [`Attach`].
    pub(crate) async fn attach(&self, session_id: Option<&str>) -> Attach {
        if self.is_dead() {
            return Attach::Dead;
        }
        match self.fanout.lock().await.attach(session_id) {
            Some(rx) => Attach::Stream(rx),
            None => Attach::Busy,
        }
    }

    /// Mark the agent gone and end all SSE streams
    async fn mark_dead(&self) {
        self.dead.store(true, Ordering::SeqCst);
        self.fanout.lock().await.close();
    }
}

/// Outcome of attaching an SSE stream to an agent sink
pub(crate) enum Attach {
    /// New stream; queued messages (published before the attach) are included
    Stream(tokio::sync::mpsc::UnboundedReceiver<String>),
    /// Agent gone / connection closed
    Dead,
    /// Sink already has a live stream
    Busy,
}

/// Spawn the agent process and start its dispatcher tasks.
///
/// The dispatcher suppresses exactly one message: the JSON-RPC response whose
/// `id` equals the `initialize` request's `id` — that one is delivered to
/// `init_tx` so the POST handler can answer synchronously, as the ACP
/// HTTP/SSE transport requires. Everything else fans out to the SSE sinks.
/// When the agent's stdout reaches EOF (process exit), the initialize
/// response channel is dropped so a pending handshake fails fast.
pub(crate) fn spawn(
    spec: &AgentSpec,
    init_id: Value,
) -> Result<(Arc<Agent>, oneshot::Receiver<String>)> {
    let mut child = Command::new(&spec.command)
        .args(&spec.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| {
            Error::io_other(&format!(
                "failed to start agent command '{}': {e}",
                spec.command
            ))
        })?;

    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| Error::io_other("no agent stdin"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| Error::io_other("no agent stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| Error::io_other("no agent stderr"))?;

    let agent = Arc::new(Agent {
        stdin: Mutex::new(stdin),
        child: Mutex::new(Some(child)),
        dead: AtomicBool::new(false),
        fanout: Mutex::new(Fanout::default()),
    });
    let (init_tx, init_rx) = oneshot::channel::<String>();

    spawn_stdout_reader(
        agent.clone(),
        stdout,
        init_id,
        init_tx,
        spec.command.clone(),
    );
    spawn_stderr_logger(spec.command.clone(), stderr);

    Ok((agent, init_rx))
}

/// Read agent stdout lines: route the initialize response to `init_tx`,
/// everything else to the fan-out. On EOF the agent is considered gone.
fn spawn_stdout_reader(
    agent: Arc<Agent>,
    stdout: ChildStdout,
    init_id: Value,
    init_tx: oneshot::Sender<String>,
    command: String,
) {
    tokio::spawn(async move {
        let mut init_pending = Some(init_tx);
        let mut lines = BufReader::new(stdout).lines();

        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            metrics::counter!("acp_messages_processed_total").increment(1);

            let msg: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(e) => {
                    warn!(agent = %command, error = %e, "Ignoring non-JSON agent output");
                    metrics::counter!("acp_errors_total", "op" => "parse").increment(1);
                    continue;
                }
            };

            // The initialize response answers the POST body directly.
            if is_response_to(&msg, &init_id)
                && let Some(tx) = init_pending.take()
            {
                let _ = tx.send(trimmed.to_string());
                continue;
            }

            let sid = route_session_id(&msg);
            agent.fanout.lock().await.publish(trimmed, sid.as_deref());
        }

        // stdout EOF: the agent exited or its pipe broke. Dropping the task
        // also drops any pending initialize sender, failing the handshake.
        debug!(agent = %command, "agent stdout closed — agent is gone");
        agent.mark_dead().await;
    });
}

/// Log agent stderr lines (never interleaved with the protocol stream).
fn spawn_stderr_logger(command: String, stderr: ChildStderr) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if !line.trim().is_empty() {
                debug!(agent = %command, line = %line, "agent stderr");
            }
        }
    });
}

/// True if `msg` is a JSON-RPC response (no `method`) carrying the request `id`.
pub(crate) fn is_response_to(msg: &Value, id: &Value) -> bool {
    msg.get("method").is_none()
        && (msg.get("result").is_some() || msg.get("error").is_some())
        && msg.get("id").is_some_and(|i| i == id)
}
