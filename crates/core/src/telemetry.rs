//! Anonymous, opt-out product telemetry.
//!
//! No PII, secrets, URLs, stream keys, usernames, chat text, or raw error
//! messages are ever collected. Each telemetry category (environment, feature
//! usage, and error categories) can be individually toggled in Settings.

use crate::chat::automations::{self, alerts};
use crate::config::{AppConfig, ConfigHandle, StoredConfig};
use crate::metrics::Metrics;
use anyhow::{Context, Result};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{self, Instant, MissedTickBehavior};

const TELEMETRY_STATE_ROW_ID: i64 = 2;
const MIXPANEL_TRACK_URL: &str = "https://api.mixpanel.com/track?ip=0&verbose=1";
const MIXPANEL_PROJECT_TOKEN: &str = "5874fad6ab4b51cc281493a8bacb75e2";

const STARTUP_DELAY: Duration = Duration::from_secs(30);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(12 * 60 * 60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_FLUSH_TIMEOUT: Duration = Duration::from_secs(6);
const FFMPEG_VERSION_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug)]
struct ReporterHandle {
    shutdown_tx: oneshot::Sender<()>,
    join_handle: JoinHandle<()>,
}

#[derive(Debug, Serialize, Deserialize)]
struct StoredTelemetryState {
    installation_id: String,
}

/// Returns `true` when telemetry has been disabled via `DO_NOT_TRACK` or
/// `RTMP_MANAGER_TELEMETRY`.
pub fn env_opted_out() -> bool {
    if let Ok(value) = std::env::var("DO_NOT_TRACK") {
        let trimmed = value.trim();
        if !trimmed.is_empty()
            && trimmed != "0"
            && !trimmed.eq_ignore_ascii_case("false")
            && !trimmed.eq_ignore_ascii_case("no")
        {
            return true;
        }
    }
    if let Ok(value) = std::env::var("RTMP_MANAGER_TELEMETRY") {
        let trimmed = value.trim();
        if trimmed == "0"
            || trimmed.eq_ignore_ascii_case("false")
            || trimmed.eq_ignore_ascii_case("off")
            || trimmed.eq_ignore_ascii_case("no")
        {
            return true;
        }
    }
    false
}

/// Shared, lock-free usage and error counters recorded across the application.
#[derive(Debug)]
pub struct Telemetry {
    installation_id: String,
    ffmpeg_major_version: String,
    streams_started: AtomicU64,
    chat_overlay_connections: AtomicU64,
    alerts_overlay_connections: AtomicU64,
    relay_failures: AtomicU64,
    preview_failures: AtomicU64,
    chat_errors: AtomicU64,
    reporter: Mutex<Option<ReporterHandle>>,
}

impl Telemetry {
    pub async fn load_or_create(db: &toasty::Db) -> Result<Arc<Self>> {
        let installation_id = load_or_create_installation_id(db).await?;
        let ffmpeg_major_version = detect_ffmpeg_major_version().await;
        Ok(Arc::new(Self::new(installation_id, ffmpeg_major_version)))
    }

    pub fn with_installation_id(installation_id: String) -> Self {
        Self::new(installation_id, "unknown".to_owned())
    }

    fn new(installation_id: String, ffmpeg_major_version: String) -> Self {
        Self {
            installation_id,
            ffmpeg_major_version,
            streams_started: AtomicU64::new(0),
            chat_overlay_connections: AtomicU64::new(0),
            alerts_overlay_connections: AtomicU64::new(0),
            relay_failures: AtomicU64::new(0),
            preview_failures: AtomicU64::new(0),
            chat_errors: AtomicU64::new(0),
            reporter: Mutex::new(None),
        }
    }

    pub fn installation_id(&self) -> &str {
        &self.installation_id
    }

    pub fn record_stream_started(&self) {
        self.streams_started.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_chat_overlay_connected(&self) {
        self.chat_overlay_connections
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_alerts_overlay_connected(&self) {
        self.alerts_overlay_connections
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_relay_failure(&self) {
        self.relay_failures.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_preview_failure(&self) {
        self.preview_failures.fetch_add(1, Ordering::Relaxed);
    }

    pub fn preview_failures(&self) -> u64 {
        self.preview_failures.load(Ordering::Relaxed)
    }

    pub fn record_chat_error(&self) {
        self.chat_errors.fetch_add(1, Ordering::Relaxed);
    }

    /// Spawns the background reporter unless telemetry is disabled in the environment.
    pub fn spawn_reporter(self: &Arc<Self>, config: ConfigHandle, metrics: Arc<Metrics>) {
        if env_opted_out() {
            tracing::info!("Telemetry disabled by environment variable");
            return;
        }

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let telemetry = Arc::clone(self);
        let join_handle = tokio::spawn(async move {
            let client = match reqwest::Client::builder()
                // Keep failed deltas for the next report.
                .retry(reqwest::retry::never())
                .build()
            {
                Ok(client) => client,
                Err(_) => {
                    tracing::debug!("Could not initialize telemetry HTTP client");
                    return;
                }
            };
            Reporter {
                telemetry,
                config,
                metrics,
                client,
                last_reported: CumulativeTotals::default(),
            }
            .run(shutdown_rx)
            .await;
        });

        let previous = self.reporter.lock().replace(ReporterHandle {
            shutdown_tx,
            join_handle,
        });
        if let Some(prev) = previous {
            prev.join_handle.abort();
        }
    }

    /// Signals the background reporter to flush any unsent counters and waits
    /// (up to `SHUTDOWN_FLUSH_TIMEOUT`) for the final `instance_shutdown` event to complete.
    pub async fn shutdown(&self) {
        let Some(mut handle) = self.reporter.lock().take() else {
            return;
        };
        let _ = handle.shutdown_tx.send(());
        if time::timeout(SHUTDOWN_FLUSH_TIMEOUT, &mut handle.join_handle)
            .await
            .is_err()
        {
            handle.join_handle.abort();
            tracing::debug!("Timed out waiting for telemetry shutdown flush");
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct CumulativeTotals {
    streams_started: u64,
    chat_overlay_connections: u64,
    alerts_overlay_connections: u64,
    automations_executed: u64,
    automations_failed: u64,
    relay_failures: u64,
    preview_failures: u64,
    chat_errors: u64,
    webhooks_rejected: u64,
}

impl CumulativeTotals {
    fn snapshot(telemetry: &Telemetry, metrics: &Metrics) -> Self {
        Self {
            streams_started: telemetry.streams_started.load(Ordering::Relaxed),
            chat_overlay_connections: telemetry.chat_overlay_connections.load(Ordering::Relaxed),
            alerts_overlay_connections: telemetry
                .alerts_overlay_connections
                .load(Ordering::Relaxed),
            automations_executed: metrics.current_automations_executed(),
            automations_failed: metrics.current_automations_failed(),
            relay_failures: telemetry.relay_failures.load(Ordering::Relaxed),
            preview_failures: telemetry.preview_failures.load(Ordering::Relaxed),
            chat_errors: telemetry.chat_errors.load(Ordering::Relaxed),
            webhooks_rejected: metrics.current_webhooks_rejected(),
        }
    }

    fn delta_since(&self, previous: &Self) -> Self {
        Self {
            streams_started: self
                .streams_started
                .saturating_sub(previous.streams_started),
            chat_overlay_connections: self
                .chat_overlay_connections
                .saturating_sub(previous.chat_overlay_connections),
            alerts_overlay_connections: self
                .alerts_overlay_connections
                .saturating_sub(previous.alerts_overlay_connections),
            automations_executed: self
                .automations_executed
                .saturating_sub(previous.automations_executed),
            automations_failed: self
                .automations_failed
                .saturating_sub(previous.automations_failed),
            relay_failures: self.relay_failures.saturating_sub(previous.relay_failures),
            preview_failures: self
                .preview_failures
                .saturating_sub(previous.preview_failures),
            chat_errors: self.chat_errors.saturating_sub(previous.chat_errors),
            webhooks_rejected: self
                .webhooks_rejected
                .saturating_sub(previous.webhooks_rejected),
        }
    }
}

struct Reporter {
    telemetry: Arc<Telemetry>,
    config: ConfigHandle,
    metrics: Arc<Metrics>,
    client: reqwest::Client,
    last_reported: CumulativeTotals,
}

#[derive(Deserialize)]
struct TrackResponse {
    status: u8,
}

impl Reporter {
    async fn run(mut self, mut shutdown: oneshot::Receiver<()>) {
        let mut ticker = time::interval_at(Instant::now() + STARTUP_DELAY, HEARTBEAT_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut next_event = "instance_started";

        loop {
            tokio::select! {
                biased;
                result = &mut shutdown => {
                    if result.is_ok() {
                        self.send("instance_shutdown").await;
                    }
                    break;
                }
                _ = ticker.tick() => {
                    let event = std::mem::replace(&mut next_event, "instance_heartbeat");
                    self.send(event).await;
                    if event == "instance_started" {
                        ticker.reset();
                    }
                }
            }
        }
    }

    async fn send(&mut self, event: &'static str) {
        let config = self.config.get();
        if !config.server.telemetry_enabled {
            return;
        }

        let current = CumulativeTotals::snapshot(&self.telemetry, &self.metrics);
        let deltas = current.delta_since(&self.last_reported);
        let mut properties = self.properties(&config, deltas).await;
        properties.insert("token".into(), MIXPANEL_PROJECT_TOKEN.into());
        properties.insert("mp_lib".into(), "rust".into());
        let payload = json!([{ "event": event, "properties": properties }]);

        let request = async {
            let response = self
                .client
                .post(MIXPANEL_TRACK_URL)
                .json(&payload)
                .send()
                .await?;
            response.error_for_status()?.json::<TrackResponse>().await
        };
        match time::timeout(REQUEST_TIMEOUT, request).await {
            Ok(Ok(TrackResponse { status: 1 })) => {
                self.last_reported = current;
                tracing::debug!(event, "Mixpanel accepted telemetry event");
            }
            Ok(_) => tracing::debug!(event, "Mixpanel telemetry delivery failed"),
            Err(_) => tracing::debug!(event, "Mixpanel telemetry request timed out"),
        }
    }

    async fn properties(
        &self,
        config: &AppConfig,
        deltas: CumulativeTotals,
    ) -> HashMap<String, Value> {
        let mut properties = HashMap::from([
            ("app_version".into(), json!(env!("CARGO_PKG_VERSION"))),
            (
                "distinct_id".into(),
                json!(self.telemetry.installation_id()),
            ),
            ("ip".into(), json!("0")),
        ]);

        if config.server.telemetry_environment {
            properties.extend([
                ("os".into(), json!(std::env::consts::OS)),
                ("arch".into(), json!(std::env::consts::ARCH)),
                (
                    "ffmpeg_major_version".into(),
                    json!(self.telemetry.ffmpeg_major_version),
                ),
            ]);
        }

        if config.server.telemetry_usage {
            let db = self.config.database();
            let automations_enabled = automations::export_all(db)
                .await
                .map(|items| items.iter().filter(|a| a.enabled).count())
                .unwrap_or(0);
            let media_total_count = alerts::list(db).await.map(|items| items.len()).unwrap_or(0);
            let targets_enabled = config
                .targets
                .iter()
                .filter(|t| config.is_target_effectively_enabled(t))
                .count();

            properties.extend([
                ("streams_started".into(), json!(deltas.streams_started)),
                ("targets_enabled".into(), json!(targets_enabled)),
                ("automations_enabled".into(), json!(automations_enabled)),
                (
                    "automations_executed".into(),
                    json!(deltas.automations_executed),
                ),
                ("media_total_count".into(), json!(media_total_count)),
                (
                    "chat_overlay_connected".into(),
                    json!(deltas.chat_overlay_connections > 0),
                ),
                (
                    "alerts_overlay_connected".into(),
                    json!(deltas.alerts_overlay_connections > 0),
                ),
            ]);
        }

        if config.server.telemetry_errors {
            properties.extend([
                ("relay_failures".into(), json!(deltas.relay_failures)),
                ("preview_failures".into(), json!(deltas.preview_failures)),
                (
                    "automations_failed".into(),
                    json!(deltas.automations_failed),
                ),
                (
                    "chat_errors".into(),
                    json!(deltas.chat_errors.saturating_add(deltas.webhooks_rejected)),
                ),
            ]);
        }

        properties
    }
}

async fn detect_ffmpeg_major_version() -> String {
    let output = tokio::time::timeout(
        FFMPEG_VERSION_TIMEOUT,
        tokio::process::Command::new("ffmpeg")
            .arg("-version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output(),
    )
    .await;

    match output {
        Ok(Ok(out)) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            parse_ffmpeg_major_version(&stdout)
        }
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => "missing".to_owned(),
        _ => "unknown".to_owned(),
    }
}

fn parse_ffmpeg_major_version(stdout: &str) -> String {
    let Some(first_line) = stdout.lines().next() else {
        return "unknown".to_owned();
    };
    let Some(rest) = first_line.strip_prefix("ffmpeg version ") else {
        return "unknown".to_owned();
    };
    let Some(token) = rest.split_whitespace().next() else {
        return "unknown".to_owned();
    };
    let normalized = token.strip_prefix('n').unwrap_or(token);
    if normalized.starts_with("N-") || normalized.eq_ignore_ascii_case("git") {
        return "git".to_owned();
    }
    let major = normalized.split('.').next().unwrap_or("");
    if !major.is_empty() && major.chars().all(|c| c.is_ascii_digit()) {
        major.to_owned()
    } else {
        "unknown".to_owned()
    }
}

async fn load_or_create_installation_id(db: &toasty::Db) -> Result<String> {
    let mut database = db.clone();
    if let Some(record) =
        StoredConfig::filter(StoredConfig::fields().id().eq(TELEMETRY_STATE_ROW_ID))
            .first()
            .exec(&mut database)
            .await?
        && let Ok(state) = serde_json::from_str::<StoredTelemetryState>(&record.data)
        && !state.installation_id.trim().is_empty()
    {
        return Ok(state.installation_id);
    }

    let mut bytes = [0u8; 16];
    aws_lc_rs::rand::fill(&mut bytes).context("Failed to generate random installation ID")?;
    let installation_id = uuid::Builder::from_random_bytes(bytes)
        .into_uuid()
        .to_string();
    let data = serde_json::to_string(&StoredTelemetryState {
        installation_id: installation_id.clone(),
    })?;

    if let Some(mut record) =
        StoredConfig::filter(StoredConfig::fields().id().eq(TELEMETRY_STATE_ROW_ID))
            .first()
            .exec(&mut database)
            .await?
    {
        record.update().data(data).exec(&mut database).await?;
    } else {
        toasty::create!(StoredConfig {
            id: TELEMETRY_STATE_ROW_ID,
            data,
        })
        .exec(&mut database)
        .await?;
    }

    Ok(installation_id)
}
