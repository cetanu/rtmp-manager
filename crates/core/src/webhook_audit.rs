use anyhow::Result;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::mpsc;
#[cfg(test)]
use tokio::sync::oneshot;

pub const CAPACITY: usize = 25;
pub const MAX_PAYLOAD_BYTES: usize = 128 * 1024;
const MAX_HEADERS: usize = 64;
const MAX_HEADER_VALUE_BYTES: usize = 512;

#[derive(Debug, toasty::Model)]
#[table = "webhook_audit"]
struct StoredWebhookAudit {
    #[key]
    id: u64,
    timestamp_ms: u64,
    method: String,
    platform: String,
    outcome: String,
    status_code: u64,
    detail: Option<String>,
    content_type: Option<String>,
    headers_json: String,
    payload: String,
    body_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebhookOutcome {
    Accepted,
    Duplicate,
    Rejected,
    Error,
}

impl WebhookOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Duplicate => "duplicate",
            Self::Rejected => "rejected",
            Self::Error => "error",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Accepted => "Accepted",
            Self::Duplicate => "Duplicate",
            Self::Rejected => "Rejected",
            Self::Error => "Error",
        }
    }

    fn parse(value: &str) -> Self {
        match value {
            "accepted" => Self::Accepted,
            "duplicate" => Self::Duplicate,
            "rejected" => Self::Rejected,
            _ => Self::Error,
        }
    }
}

#[derive(Clone, Debug)]
pub struct WebhookAuditRecord<'a> {
    pub method: &'a str,
    pub platform: &'a str,
    pub outcome: WebhookOutcome,
    pub status_code: u16,
    pub detail: Option<&'a str>,
    pub content_type: Option<&'a str>,
    pub headers: &'a [(String, String)],
    pub body: &'a [u8],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebhookAuditSummary {
    pub id: u64,
    pub timestamp_ms: u128,
    pub method: String,
    pub platform: String,
    pub outcome: WebhookOutcome,
    pub status_code: u16,
    pub detail: Option<String>,
    pub content_type: Option<String>,
    pub body_bytes: usize,
}

#[derive(Clone, Debug)]
pub struct WebhookAuditEntry {
    pub id: u64,
    pub timestamp_ms: u128,
    pub method: String,
    pub platform: String,
    pub outcome: WebhookOutcome,
    pub status_code: u16,
    pub detail: Option<String>,
    pub content_type: Option<String>,
    pub headers: Vec<(String, String)>,
    pub payload: String,
    pub body_bytes: usize,
}

impl WebhookAuditEntry {
    pub fn summary(&self) -> WebhookAuditSummary {
        WebhookAuditSummary {
            id: self.id,
            timestamp_ms: self.timestamp_ms,
            method: self.method.clone(),
            platform: self.platform.clone(),
            outcome: self.outcome,
            status_code: self.status_code,
            detail: self.detail.clone(),
            content_type: self.content_type.clone(),
            body_bytes: self.body_bytes,
        }
    }
}

enum PersistCommand {
    Insert(Arc<WebhookAuditEntry>),
    #[cfg(test)]
    Flush(oneshot::Sender<()>),
}

pub struct WebhookAudit {
    entries: Mutex<VecDeque<Arc<WebhookAuditEntry>>>,
    next_id: AtomicU64,
    changed: tokio::sync::watch::Sender<()>,
    persist_tx: Option<mpsc::UnboundedSender<PersistCommand>>,
}

impl Default for WebhookAudit {
    fn default() -> Self {
        Self::new()
    }
}

impl WebhookAudit {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(VecDeque::with_capacity(CAPACITY)),
            next_id: AtomicU64::new(1),
            changed: tokio::sync::watch::channel(()).0,
            persist_tx: None,
        }
    }

    pub async fn load(mut db: toasty::Db) -> Result<Self> {
        let mut rows = StoredWebhookAudit::all()
            .order_by(StoredWebhookAudit::fields().id().desc())
            .limit(CAPACITY)
            .exec(&mut db)
            .await?;
        rows.reverse();

        let mut entries = VecDeque::with_capacity(CAPACITY);
        let mut max_id = 0u64;
        for row in rows {
            max_id = max_id.max(row.id);
            let headers = serde_json::from_str(&row.headers_json).unwrap_or_default();
            entries.push_back(Arc::new(WebhookAuditEntry {
                id: row.id,
                timestamp_ms: u128::from(row.timestamp_ms),
                method: row.method,
                platform: row.platform,
                outcome: WebhookOutcome::parse(&row.outcome),
                status_code: u16::try_from(row.status_code).unwrap_or(500),
                detail: row.detail,
                content_type: row.content_type,
                headers,
                payload: row.payload,
                body_bytes: usize::try_from(row.body_bytes).unwrap_or(usize::MAX),
            }));
        }

        let (persist_tx, mut persist_rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(cmd) = persist_rx.recv().await {
                match cmd {
                    PersistCommand::Insert(entry) => {
                        if let Err(error) = persist_entry(&mut db, &entry).await {
                            tracing::warn!("Failed to persist webhook audit entry: {error:#}");
                        }
                    }
                    #[cfg(test)]
                    PersistCommand::Flush(tx) => {
                        let _ = tx.send(());
                    }
                }
            }
        });

        Ok(Self {
            entries: Mutex::new(entries),
            next_id: AtomicU64::new(max_id.saturating_add(1)),
            changed: tokio::sync::watch::channel(()).0,
            persist_tx: Some(persist_tx),
        })
    }

    #[cfg(test)]
    pub(crate) async fn flush(&self) {
        if let Some(tx) = &self.persist_tx {
            let (done_tx, done_rx) = oneshot::channel();
            if tx.send(PersistCommand::Flush(done_tx)).is_ok() {
                let _ = done_rx.await;
            }
        }
    }

    pub fn record(&self, record: WebhookAuditRecord<'_>) {
        let entry = Arc::new(WebhookAuditEntry {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            timestamp_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
            method: record.method.to_owned(),
            platform: record.platform.to_owned(),
            outcome: record.outcome,
            status_code: record.status_code,
            detail: record
                .detail
                .map(str::trim)
                .filter(|detail| !detail.is_empty())
                .map(str::to_owned),
            content_type: record.content_type.map(str::to_owned),
            headers: sanitize_headers(record.headers),
            payload: String::from_utf8_lossy(
                &record.body[..record.body.len().min(MAX_PAYLOAD_BYTES)],
            )
            .into_owned(),
            body_bytes: record.body.len(),
        });
        let evicted = {
            let mut entries = self.entries.lock();
            let evicted = if entries.len() == CAPACITY {
                entries.pop_front()
            } else {
                None
            };
            entries.push_back(Arc::clone(&entry));
            evicted
        };
        drop(evicted);
        if let Some(tx) = &self.persist_tx {
            let _ = tx.send(PersistCommand::Insert(entry));
        }
        self.changed.send_replace(());
    }

    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<()> {
        self.changed.subscribe()
    }

    pub fn summaries(&self) -> Vec<WebhookAuditSummary> {
        self.entries
            .lock()
            .iter()
            .rev()
            .map(|entry| entry.summary())
            .collect()
    }

    pub fn get(&self, id: u64) -> Option<Arc<WebhookAuditEntry>> {
        self.entries
            .lock()
            .iter()
            .rev()
            .find(|entry| entry.id == id)
            .cloned()
    }

    pub fn snapshot(&self) -> Vec<WebhookAuditEntry> {
        self.entries
            .lock()
            .iter()
            .rev()
            .map(|entry| (**entry).clone())
            .collect()
    }
}

async fn persist_entry(db: &mut toasty::Db, entry: &WebhookAuditEntry) -> Result<()> {
    let headers_json = serde_json::to_string(&entry.headers)?;
    let mut builder = StoredWebhookAudit::create()
        .id(entry.id)
        .timestamp_ms(u64::try_from(entry.timestamp_ms).unwrap_or(u64::MAX))
        .method(&entry.method)
        .platform(&entry.platform)
        .outcome(entry.outcome.as_str())
        .status_code(u64::from(entry.status_code))
        .headers_json(headers_json)
        .payload(&entry.payload)
        .body_bytes(u64::try_from(entry.body_bytes).unwrap_or(u64::MAX));
    if let Some(detail) = &entry.detail {
        builder = builder.detail(detail);
    }
    if let Some(content_type) = &entry.content_type {
        builder = builder.content_type(content_type);
    }
    builder.exec(db).await?;

    toasty::sql::statement(
        "DELETE FROM webhook_audit WHERE id NOT IN (SELECT id FROM webhook_audit ORDER BY id DESC LIMIT ?1)",
    )
    .bind(CAPACITY as i64)
    .exec(db)
    .await?;
    Ok(())
}

fn sanitize_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    let mut sanitized: Vec<(String, String)> = headers
        .iter()
        .take(MAX_HEADERS)
        .map(|(name, value)| {
            let lower = name.to_ascii_lowercase();
            let safe_value = if is_sensitive_header(&lower) {
                "[redacted]".to_owned()
            } else {
                truncate_utf8(value, MAX_HEADER_VALUE_BYTES)
            };
            (lower, safe_value)
        })
        .collect();
    sanitized.sort();
    sanitized
}

fn is_sensitive_header(name: &str) -> bool {
    matches!(
        name,
        "authorization" | "proxy-authorization" | "cookie" | "set-cookie" | "x-api-key"
    )
}

fn truncate_utf8(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &value[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retains_the_latest_entries_in_newest_first_order() {
        let audit = WebhookAudit::new();
        for number in 0..(CAPACITY + 3) {
            audit.record(WebhookAuditRecord {
                method: "POST",
                platform: "x",
                outcome: WebhookOutcome::Accepted,
                status_code: 200,
                detail: Some("Accepted"),
                content_type: Some("application/json"),
                headers: &[],
                body: number.to_string().as_bytes(),
            });
        }
        let entries = audit.snapshot();
        assert_eq!(entries.len(), CAPACITY);
        assert_eq!(entries.first().unwrap().payload, (CAPACITY + 2).to_string());
        assert_eq!(entries.last().unwrap().payload, "3");
    }

    #[test]
    fn redacts_sensitive_headers_and_sorts_entries() {
        let audit = WebhookAudit::new();
        let headers = vec![
            ("X-Test".to_owned(), "hello".to_owned()),
            ("Authorization".to_owned(), "Bearer super-secret".to_owned()),
            ("Cookie".to_owned(), "session=abc".to_owned()),
        ];
        audit.record(WebhookAuditRecord {
            method: "POST",
            platform: "unknown",
            outcome: WebhookOutcome::Rejected,
            status_code: 400,
            detail: Some("Webhook signature is missing"),
            content_type: Some("text/plain"),
            headers: &headers,
            body: b"ping",
        });
        let entries = audit.snapshot();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].headers,
            vec![
                ("authorization".to_owned(), "[redacted]".to_owned()),
                ("cookie".to_owned(), "[redacted]".to_owned()),
                ("x-test".to_owned(), "hello".to_owned()),
            ]
        );
    }

    #[test]
    fn summaries_and_get_by_id_preserve_order_retention_and_eviction() {
        let audit = WebhookAudit::new();
        for number in 0..(CAPACITY + 3) {
            let body = format!(r#"{{"n":{number}}}"#);
            audit.record(WebhookAuditRecord {
                method: "POST",
                platform: "kick",
                outcome: WebhookOutcome::Accepted,
                status_code: 200,
                detail: Some("Accepted"),
                content_type: Some("application/json"),
                headers: &[("Authorization".to_owned(), "Bearer secret".to_owned())],
                body: body.as_bytes(),
            });
        }

        let summaries = audit.summaries();
        assert_eq!(summaries.len(), CAPACITY);
        // IDs start at 1; entries 1..=3 were evicted, 4..=(CAPACITY + 3) remain newest-first.
        assert_eq!(summaries.first().unwrap().id, (CAPACITY + 3) as u64);
        assert_eq!(summaries.last().unwrap().id, 4);

        // Evicted IDs return None gracefully.
        assert!(audit.get(1).is_none());
        assert!(audit.get(2).is_none());
        assert!(audit.get(3).is_none());

        // Retained IDs resolve via Arc without cloning payload bytes.
        let oldest = audit.get(4).expect("oldest retained entry exists");
        let oldest_again = audit.get(4).expect("second lookup returns same Arc");
        assert!(Arc::ptr_eq(&oldest, &oldest_again));
        assert_eq!(oldest.payload, r#"{"n":3}"#);
        assert_eq!(oldest.body_bytes, oldest.payload.len());
        assert_eq!(
            oldest.headers,
            vec![("authorization".to_owned(), "[redacted]".to_owned())]
        );

        let newest = audit
            .get((CAPACITY + 3) as u64)
            .expect("newest entry exists");
        assert_eq!(newest.payload, format!(r#"{{"n":{}}}"#, CAPACITY + 2));
        assert_eq!(newest.body_bytes, summaries.first().unwrap().body_bytes);
    }

    #[test]
    fn records_full_body_byte_count_when_payload_is_truncated() {
        let audit = WebhookAudit::new();
        let oversized = vec![b'x'; MAX_PAYLOAD_BYTES + 256];
        audit.record(WebhookAuditRecord {
            method: "POST",
            platform: "x",
            outcome: WebhookOutcome::Accepted,
            status_code: 200,
            detail: None,
            content_type: Some("text/plain"),
            headers: &[],
            body: &oversized,
        });

        let summary = audit.summaries().pop().expect("summary recorded");
        assert_eq!(summary.body_bytes, oversized.len());

        let entry = audit.get(summary.id).expect("entry recorded");
        assert_eq!(entry.body_bytes, oversized.len());
        assert_eq!(entry.payload.len(), MAX_PAYLOAD_BYTES);
    }

    #[tokio::test]
    async fn persists_and_restores_latest_entries_across_restarts() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rtmp-webhook-audit-test-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("config.sqlite3");
        let db = crate::db::connect(&db_path).await.unwrap();
        crate::db::run_migrations(&db).await.unwrap();

        let audit = WebhookAudit::load(db.clone()).await.unwrap();
        for number in 0..(CAPACITY + 3) {
            audit.record(WebhookAuditRecord {
                method: "POST",
                platform: "kick",
                outcome: WebhookOutcome::Accepted,
                status_code: 200,
                detail: Some("Accepted"),
                content_type: Some("application/json"),
                headers: &[("Authorization".to_owned(), "Bearer secret".to_owned())],
                body: format!(r#"{{"n":{number}}}"#).as_bytes(),
            });
        }
        audit.flush().await;
        drop(audit);

        // Simulate restart by loading from the same database.
        let restored = WebhookAudit::load(db.clone()).await.unwrap();
        let entries = restored.snapshot();
        assert_eq!(entries.len(), CAPACITY);
        assert_eq!(entries.first().unwrap().id, (CAPACITY + 3) as u64);
        assert_eq!(
            entries.first().unwrap().payload,
            format!(r#"{{"n":{}}}"#, CAPACITY + 2)
        );
        assert_eq!(entries.last().unwrap().id, 4);
        assert_eq!(entries.last().unwrap().payload, r#"{"n":3}"#);
        assert_eq!(
            entries.first().unwrap().headers,
            vec![("authorization".to_owned(), "[redacted]".to_owned())]
        );

        // New entries continue with monotonic IDs after restart.
        restored.record(WebhookAuditRecord {
            method: "POST",
            platform: "x",
            outcome: WebhookOutcome::Rejected,
            status_code: 400,
            detail: Some("Bad signature"),
            content_type: Some("text/plain"),
            headers: &[],
            body: b"after-restart",
        });
        restored.flush().await;

        let latest = restored.summaries().into_iter().next().unwrap();
        assert_eq!(latest.id, (CAPACITY + 4) as u64);
        assert_eq!(latest.outcome, WebhookOutcome::Rejected);
        assert_eq!(latest.status_code, 400);

        std::fs::remove_dir_all(dir).unwrap();
    }
}
