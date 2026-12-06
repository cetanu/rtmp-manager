use parking_lot::Mutex;
use serde::Serialize;
use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::sync::broadcast;
use tracing::{Event, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;

pub const CAPACITY: usize = 500;
static LOGS: OnceLock<Arc<LogBuffer>> = OnceLock::new();

#[derive(Clone, Debug, Serialize)]
pub struct LogEntry {
    pub id: u64,
    pub timestamp_ms: u128,
    pub level: String,
    pub target: String,
    pub message: String,
}

struct LogBufferState {
    entries: VecDeque<Arc<LogEntry>>,
    next_id: u64,
}

pub struct LogBuffer {
    state: Mutex<LogBufferState>,
    error_count: AtomicU64,
    warn_count: AtomicU64,
    snapshot_count: AtomicU64,
    sender: broadcast::Sender<Arc<LogEntry>>,
}

pub fn init() -> (Arc<LogBuffer>, LogLayer) {
    let buffer = Arc::new(LogBuffer::new());
    let _ = LOGS.set(Arc::clone(&buffer));
    (Arc::clone(&buffer), LogLayer { buffer })
}

pub fn global() -> anyhow::Result<Arc<LogBuffer>> {
    LOGS.get()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("log buffer is not initialized"))
}

impl Default for LogBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl LogBuffer {
    pub fn new() -> Self {
        let (sender, _) = broadcast::channel(CAPACITY);
        Self {
            state: Mutex::new(LogBufferState {
                entries: VecDeque::with_capacity(CAPACITY),
                next_id: 1,
            }),
            error_count: AtomicU64::new(0),
            warn_count: AtomicU64::new(0),
            snapshot_count: AtomicU64::new(0),
            sender,
        }
    }

    pub fn error_count(&self) -> u64 {
        self.error_count.load(Ordering::Relaxed)
    }

    pub fn warn_count(&self) -> u64 {
        self.warn_count.load(Ordering::Relaxed)
    }

    #[doc(hidden)]
    pub fn snapshot_count(&self) -> u64 {
        self.snapshot_count.load(Ordering::Relaxed)
    }

    pub fn snapshot_shared(&self) -> Vec<Arc<LogEntry>> {
        self.snapshot_count.fetch_add(1, Ordering::Relaxed);
        self.state.lock().entries.iter().cloned().collect()
    }

    pub fn snapshot(&self) -> Vec<LogEntry> {
        self.snapshot_shared()
            .into_iter()
            .map(|entry| (*entry).clone())
            .collect()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<LogEntry>> {
        self.sender.subscribe()
    }

    pub fn subscribe_with_snapshot(
        &self,
    ) -> (Vec<Arc<LogEntry>>, broadcast::Receiver<Arc<LogEntry>>) {
        self.snapshot_count.fetch_add(1, Ordering::Relaxed);
        let state = self.state.lock();
        let receiver = self.sender.subscribe();
        let snapshot = state.entries.iter().cloned().collect();
        (snapshot, receiver)
    }

    pub fn push(&self, mut entry: LogEntry) {
        // Best-effort URL redaction for the live log viewer: full secret
        // redaction happens at the log call site via `redact_secrets`.
        entry.message = crate::util::redact_urls(&entry.message);
        let mut state = self.state.lock();
        entry.id = state.next_id;
        state.next_id += 1;
        let entry = Arc::new(entry);
        if state.entries.len() == CAPACITY {
            state.entries.pop_front();
        }
        state.entries.push_back(Arc::clone(&entry));
        let _ = self.sender.send(entry);
    }
}

pub struct LogLayer {
    buffer: Arc<LogBuffer>,
}

impl<S: Subscriber> Layer<S> for LogLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let metadata = event.metadata();
        match *metadata.level() {
            tracing::Level::ERROR => {
                self.buffer.error_count.fetch_add(1, Ordering::Relaxed);
            }
            tracing::Level::WARN => {
                self.buffer.warn_count.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
        let mut visitor = FieldVisitor::default();
        event.record(&mut visitor);
        self.buffer.push(LogEntry {
            id: 0,
            timestamp_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
            level: metadata.level().to_string(),
            target: metadata.target().to_string(),
            message: visitor.finish(),
        });
    }
}

#[derive(Default)]
struct FieldVisitor {
    message: Option<String>,
    fields: Vec<String>,
}

impl FieldVisitor {
    fn finish(self) -> String {
        match (self.message, self.fields.is_empty()) {
            (Some(message), false) => format!("{message} {}", self.fields.join(" ")),
            (Some(message), true) => message,
            (None, _) => self.fields.join(" "),
        }
    }
}

impl tracing::field::Visit for FieldVisitor {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.record_display(field, value);
    }

    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        self.record_display(field, value);
    }

    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        self.record_display(field, value);
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.record_display(field, value);
    }

    fn record_error(
        &mut self,
        field: &tracing::field::Field,
        value: &(dyn std::error::Error + 'static),
    ) {
        self.record_display(field, value);
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        let value = format!("{value:?}");
        if field.name() == "message" {
            self.message = Some(value);
        } else {
            self.fields.push(format!("{}={value}", field.name()));
        }
    }
}

impl FieldVisitor {
    fn record_display(&mut self, field: &tracing::field::Field, value: impl fmt::Display) {
        if field.name() == "message" {
            self.message = Some(value.to_string());
        } else {
            self.fields.push(format!("{}={value}", field.name()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    fn test_entry(message: impl Into<String>) -> LogEntry {
        LogEntry {
            id: 0,
            timestamp_ms: 0,
            level: "INFO".into(),
            target: "test".into(),
            message: message.into(),
        }
    }

    #[test]
    fn buffer_retains_only_the_latest_entries() {
        let buffer = LogBuffer::new();
        for number in 0..CAPACITY + 2 {
            buffer.push(test_entry(number.to_string()));
        }
        let entries = buffer.snapshot();
        assert_eq!(entries.len(), CAPACITY);
        assert_eq!(entries.first().unwrap().message, "2");
        assert_eq!(entries.last().unwrap().message, (CAPACITY + 1).to_string());
    }

    #[test]
    fn subscribe_with_snapshot_has_no_gaps_or_duplicates_under_concurrent_writes() {
        let buffer = Arc::new(LogBuffer::new());
        for number in 0..100 {
            buffer.push(test_entry(format!("seed-{number}")));
        }

        let writer_count = 4;
        let writes_per_thread = 60; // 240 total < CAPACITY so receiver does not lag
        let mut handles = Vec::new();
        for writer in 0..writer_count {
            let buffer = Arc::clone(&buffer);
            handles.push(thread::spawn(move || {
                for index in 0..writes_per_thread {
                    buffer.push(test_entry(format!("w{writer}-{index}")));
                }
            }));
        }

        let mut subscribers = Vec::new();
        for _ in 0..8 {
            subscribers.push(buffer.subscribe_with_snapshot());
            thread::yield_now();
        }

        for handle in handles {
            handle.join().expect("writer thread finished");
        }

        let final_snapshot = buffer.snapshot();
        let expected_last_id = (100 + writer_count * writes_per_thread) as u64;
        assert_eq!(final_snapshot.last().unwrap().id, expected_last_id);

        for (initial, mut rx) in subscribers {
            let mut combined: Vec<u64> = initial.iter().map(|entry| entry.id).collect();
            while let Ok(entry) = rx.try_recv() {
                combined.push(entry.id);
            }
            assert!(!combined.is_empty());
            assert_eq!(*combined.last().unwrap(), expected_last_id);
            for window in combined.windows(2) {
                assert_eq!(
                    window[1],
                    window[0] + 1,
                    "expected contiguous ids without gaps or duplicates"
                );
            }
        }
    }
}
