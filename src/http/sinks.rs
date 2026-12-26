//! SSE fan-out: per-connection and per-session outbound sinks with buffering.
//!
//! Agent messages are published to the connection sink, and additionally to
//! the sink of the message's session when it has one. Each sink buffers
//! messages until a `GET /acp` stream attaches; attached streams receive
//! messages directly. This mirrors the ACP HTTP/SSE transport contract: the
//! client POSTs `initialize` first and opens its SSE streams right after, so
//! messages that arrive in between must not be lost.

use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use tokio::sync::mpsc;

/// One buffered outbound SSE stream (connection-level or session-level)
#[derive(Debug, Default)]
struct Sink {
    /// Messages published before a stream attached (or while detached)
    queued: VecDeque<String>,
    /// Live SSE stream, if one is attached
    live: Option<mpsc::UnboundedSender<String>>,
}

impl Sink {
    fn publish(&mut self, msg: String) {
        if let Some(tx) = &self.live {
            if tx.send(msg.clone()).is_ok() {
                return;
            }
            // Stream died mid-send: fall through to buffering.
            self.live = None;
        }
        self.queued.push_back(msg);
    }

    /// Attach a new stream, draining the backlog. Returns None if a stream is
    /// already attached (one SSE stream per sink at a time).
    fn attach(&mut self) -> Option<mpsc::UnboundedReceiver<String>> {
        if self.live.is_some() {
            return None;
        }
        let (tx, rx) = mpsc::unbounded_channel();
        while let Some(msg) = self.queued.pop_front() {
            let _ = tx.send(msg);
        }
        self.live = Some(tx);
        Some(rx)
    }

    fn close(&mut self) {
        self.live = None;
        self.queued.clear();
    }
}

/// All outbound sinks of one agent connection
#[derive(Debug, Default)]
pub(crate) struct Fanout {
    connection: Sink,
    sessions: HashMap<String, Sink>,
}

impl Fanout {
    /// Deliver `msg` to the connection sink and, when the message belongs to
    /// a session, to that session's sink as well.
    pub(crate) fn publish(&mut self, msg: &str, session_id: Option<&str>) {
        self.connection.publish(msg.to_string());
        if let Some(sid) = session_id {
            self.sessions
                .entry(sid.to_string())
                .or_default()
                .publish(msg.to_string());
        }
    }

    /// Attach the connection-level (`session_id = None`) or a session-level
    /// stream; `None` means one is already attached.
    pub(crate) fn attach(
        &mut self,
        session_id: Option<&str>,
    ) -> Option<mpsc::UnboundedReceiver<String>> {
        match session_id {
            Some(sid) => self.sessions.entry(sid.to_string()).or_default().attach(),
            None => self.connection.attach(),
        }
    }

    /// End all live streams and discard backlogs (agent gone / connection
    /// deleted): attached SSE bodies terminate.
    pub(crate) fn close(&mut self) {
        self.connection.close();
        for sink in self.sessions.values_mut() {
            sink.close();
        }
    }
}

/// Session ID a message should be routed to: `params.sessionId` for requests
/// and notifications, `result.sessionId` for responses (e.g. `session/new`).
pub(crate) fn route_session_id(msg: &Value) -> Option<String> {
    crate::sse::extract_session_id(msg).or_else(|| {
        msg.get("result")
            .and_then(|r| r.get("sessionId"))
            .and_then(|v| v.as_str())
            .map(String::from)
    })
}
