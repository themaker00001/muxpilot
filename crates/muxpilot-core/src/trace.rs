//! Flight recorder ring buffer for observability, debugging, and regression replay.

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// Timestamped structured event captured by the daemon flight recorder.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceEvent {
    /// Monotonic event sequence ID.
    pub seq: u64,
    /// Unix timestamp in milliseconds.
    pub ts_ms: u64,
    /// Event category (`cmd_sent`, `exec_done`, `flow_pause`, `panic_recovered`, etc.).
    pub kind: String,
    /// Associated pane ID or slot, if any.
    pub pane: Option<String>,
    /// Arbitrary JSON payload.
    pub data: serde_json::Value,
}

#[derive(Debug)]
struct TraceInner {
    events: VecDeque<TraceEvent>,
    max_events: usize,
    next_seq: u64,
}

/// Thread-safe, poison-tolerant bounded flight recorder.
#[derive(Debug, Clone)]
pub struct FlightRecorder {
    inner: Arc<Mutex<TraceInner>>,
}

impl FlightRecorder {
    /// Default number of structured events kept in memory.
    pub const DEFAULT_CAPACITY: usize = 4_000;

    /// Create a new flight recorder with bounded capacity.
    #[must_use]
    pub fn new(max_events: usize) -> Self {
        let cap = max_events.max(16);
        Self {
            inner: Arc::new(Mutex::new(TraceInner {
                events: VecDeque::with_capacity(cap.min(512)),
                max_events: cap,
                next_seq: 1,
            })),
        }
    }

    /// Append a structured event to the ring buffer.
    pub fn record(&self, kind: &str, pane: Option<&str>, data: serde_json::Value) {
        let ts_ms = now_ms();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.events.len() >= guard.max_events {
            let _ = guard.events.pop_front();
        }
        let seq = guard.next_seq;
        guard.next_seq = guard.next_seq.saturating_add(1);
        guard.events.push_back(TraceEvent {
            seq,
            ts_ms,
            kind: kind.to_owned(),
            pane: pane.map(str::to_owned),
            data,
        });
    }

    /// Record a contained Rust panic without crashing the daemon.
    pub fn record_panic(&self, component: &str, message: &str) {
        self.record(
            "panic_recovered",
            None,
            serde_json::json!({
                "component": component,
                "message": message,
            }),
        );
    }

    /// Return the last `limit` recorded events.
    #[must_use]
    pub fn tail(&self, limit: usize) -> Vec<TraceEvent> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let skip = guard.events.len().saturating_sub(limit);
        guard.events.iter().skip(skip).cloned().collect()
    }

    /// Export all retained trace events as NDJSON to a file.
    pub fn export_ndjson(&self, path: &Path) -> std::io::Result<usize> {
        let snapshot = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.events.iter().cloned().collect::<Vec<_>>()
        };
        let mut out = String::new();
        for ev in &snapshot {
            if let Ok(line) = serde_json::to_string(ev) {
                out.push_str(&line);
                out.push('\n');
            }
        }
        std::fs::write(path, out)?;
        Ok(snapshot.len())
    }
}

impl Default for FlightRecorder {
    fn default() -> Self {
        Self::new(Self::DEFAULT_CAPACITY)
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn bounds_ring_and_tails_latest() {
        let rec = FlightRecorder::new(16);
        for i in 0..30 {
            rec.record("tick", Some("%1"), serde_json::json!({"i": i}));
        }
        let tail = rec.tail(3);
        assert_eq!(tail.len(), 3);
        assert_eq!(tail.first().unwrap().seq, 28);
        assert_eq!(tail.last().unwrap().seq, 30);
    }
}
