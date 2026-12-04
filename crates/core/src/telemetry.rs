//! Anonymous, opt-out product telemetry sent to PostHog.
//!
//! No PII, secrets, URLs, stream keys, usernames, chat text, or raw error
//! messages are ever collected. Only aggregate counts, booleans, app version,
//! and OS/architecture are reported on a periodic heartbeat.

use crate::chat::automations::{self, AutomationTrigger, alerts};
use crate::config::{ConfigHandle, StoredConfig};
use crate::log_buffer;
use crate::metrics::Metrics;
use anyhow::{Context, Result};
use parking_lot::Mutex;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio::task::JoinHandle;

const TELEMETRY_STATE_ROW_ID: i64 = 2;
#[cfg(not(debug_assertions))]
const DEFAULT_POSTHOG_API_KEY: Option<&str> =
    Some("phc_yokFA6NnkVGodYwM62zFALUt2YQrHuTmaH6wPEsGW8kq");
#[cfg(debug_assertions)]
const DEFAULT_POSTHOG_API_KEY: Option<&str> = None;
const DEFAULT_POSTHOG_HOST: &str = "https://us.i.posthog.com";
const COMPILE_TIME_POSTHOG_API_KEY: Option<&str> = option_env!("RTMP_MANAGER_POSTHOG_API_KEY");
const COMPILE_TIME_POSTHOG_HOST: Option<&str> = option_env!("RTMP_MANAGER_POSTHOG_HOST");

const STARTUP_DELAY: Duration = Duration::from_secs(30);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(12 * 60 * 60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_FLUSH_TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Debug)]
struct ReporterHandle {
    shutdown_tx: watch::Sender<bool>,
    join_handle: JoinHandle<()>,
}

#[derive(Debug, Serialize, Deserialize)]
struct StoredTelemetryState {
    installation_id: String,
}

#[derive(Debug, Clone)]
pub struct PostHogConfig {
    pub api_key: String,
    pub host: String,
}

impl PostHogConfig {
    /// Resolves the PostHog API key and host from runtime env vars, compile-time
    /// env vars, or the built-in release default. Returns `None` in debug builds
    /// when no key is explicitly configured.
    pub fn from_env() -> Option<Self> {
        let api_key = std::env::var("RTMP_MANAGER_POSTHOG_API_KEY")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                COMPILE_TIME_POSTHOG_API_KEY
                    .or(DEFAULT_POSTHOG_API_KEY)
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_owned)
            })?;

        let host = std::env::var("RTMP_MANAGER_POSTHOG_HOST")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                COMPILE_TIME_POSTHOG_HOST
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| DEFAULT_POSTHOG_HOST.to_owned());

        Some(Self {
            api_key,
            host: host.trim_end_matches('/').to_owned(),
        })
    }

    pub fn capture_url(&self) -> String {
        format!("{}/capture/", self.host)
    }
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

/// Shared, lock-free usage counters recorded across the application.
#[derive(Debug)]
pub struct Telemetry {
    installation_id: String,
    started_at: Instant,
    streams_started: AtomicU64,
    stream_duration_secs: AtomicU64,
    focus_mode_activations: AtomicU64,
    poll_mode_activations: AtomicU64,
    media_uploads_image: AtomicU64,
    media_uploads_video: AtomicU64,
    media_uploads_audio: AtomicU64,
    media_uploaded_bytes: AtomicU64,
    config_exports_redacted: AtomicU64,
    config_exports_encrypted: AtomicU64,
    reporter: Mutex<Option<ReporterHandle>>,
}

impl Telemetry {
    pub async fn load_or_create(db: &toasty::Db) -> Result<Arc<Self>> {
        let installation_id = load_or_create_installation_id(db).await?;
        Ok(Arc::new(Self::with_installation_id(installation_id)))
    }

    pub fn with_installation_id(installation_id: String) -> Self {
        Self {
            installation_id,
            started_at: Instant::now(),
            streams_started: AtomicU64::new(0),
            stream_duration_secs: AtomicU64::new(0),
            focus_mode_activations: AtomicU64::new(0),
            poll_mode_activations: AtomicU64::new(0),
            media_uploads_image: AtomicU64::new(0),
            media_uploads_video: AtomicU64::new(0),
            media_uploads_audio: AtomicU64::new(0),
            media_uploaded_bytes: AtomicU64::new(0),
            config_exports_redacted: AtomicU64::new(0),
            config_exports_encrypted: AtomicU64::new(0),
            reporter: Mutex::new(None),
        }
    }

    pub fn installation_id(&self) -> &str {
        &self.installation_id
    }

    pub fn record_stream_started(&self) {
        self.streams_started.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_stream_duration(&self, duration: Duration) {
        self.stream_duration_secs
            .fetch_add(duration.as_secs(), Ordering::Relaxed);
    }

    pub fn record_focus_mode_activated(&self) {
        self.focus_mode_activations.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_poll_mode_activated(&self) {
        self.poll_mode_activations.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_media_upload(&self, content_type: &str, bytes: usize) {
        if content_type.starts_with("image/") {
            self.media_uploads_image.fetch_add(1, Ordering::Relaxed);
        } else if content_type.starts_with("video/") {
            self.media_uploads_video.fetch_add(1, Ordering::Relaxed);
        } else if content_type.starts_with("audio/") {
            self.media_uploads_audio.fetch_add(1, Ordering::Relaxed);
        }
        self.media_uploaded_bytes
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }

    pub fn record_config_export_redacted(&self) {
        self.config_exports_redacted.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_config_export_encrypted(&self) {
        self.config_exports_encrypted
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Spawns the background PostHog heartbeat reporter task.
    /// Does nothing if no PostHog API key is configured or telemetry is disabled via env.
    pub fn spawn_reporter(
        self: &Arc<Self>,
        config_handle: ConfigHandle,
        metrics: Arc<Metrics>,
        http_client: Client,
    ) {
        if env_opted_out() {
            tracing::debug!("Telemetry disabled by environment variable");
            return;
        }
        let Some(posthog) = PostHogConfig::from_env() else {
            tracing::debug!("Telemetry inactive: no PostHog API key configured");
            return;
        };

        self.spawn_reporter_with_config(
            config_handle,
            metrics,
            http_client,
            posthog,
            STARTUP_DELAY,
            HEARTBEAT_INTERVAL,
        );
    }

    fn spawn_reporter_with_config(
        self: &Arc<Self>,
        config_handle: ConfigHandle,
        metrics: Arc<Metrics>,
        http_client: Client,
        posthog: PostHogConfig,
        startup_delay: Duration,
        interval: Duration,
    ) {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let telemetry = Arc::clone(self);
        let join_handle = tokio::spawn(async move {
            run_reporter_loop(
                telemetry,
                config_handle,
                metrics,
                http_client,
                posthog,
                startup_delay,
                interval,
                shutdown_rx,
            )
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
        let Some(handle) = self.reporter.lock().take() else {
            return;
        };
        let _ = handle.shutdown_tx.send(true);
        if tokio::time::timeout(SHUTDOWN_FLUSH_TIMEOUT, handle.join_handle)
            .await
            .is_err()
        {
            tracing::debug!("Timed out waiting for telemetry shutdown flush");
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct CumulativeTotals {
    streams_started: u64,
    stream_duration_secs: u64,
    errors_count: u64,
    warnings_count: u64,
    webhooks_received: u64,
    webhooks_rejected: u64,
    automations_executed: u64,
    automations_failed: u64,
    chat_messages_received: u64,
    media_uploads_image: u64,
    media_uploads_video: u64,
    media_uploads_audio: u64,
    media_uploaded_bytes: u64,
    focus_mode_activations: u64,
    poll_mode_activations: u64,
    config_exports_redacted: u64,
    config_exports_encrypted: u64,
}

impl CumulativeTotals {
    fn snapshot(telemetry: &Telemetry, metrics: &Metrics) -> Self {
        let (errors_count, warnings_count) = log_buffer::global()
            .map(|buf| (buf.error_count(), buf.warn_count()))
            .unwrap_or((0, 0));

        Self {
            streams_started: telemetry.streams_started.load(Ordering::Relaxed),
            stream_duration_secs: telemetry.stream_duration_secs.load(Ordering::Relaxed),
            errors_count,
            warnings_count,
            webhooks_received: metrics.current_webhooks_received(),
            webhooks_rejected: metrics.current_webhooks_rejected(),
            automations_executed: metrics.current_automations_executed(),
            automations_failed: metrics.current_automations_failed(),
            chat_messages_received: metrics.current_chat_messages_received(),
            media_uploads_image: telemetry.media_uploads_image.load(Ordering::Relaxed),
            media_uploads_video: telemetry.media_uploads_video.load(Ordering::Relaxed),
            media_uploads_audio: telemetry.media_uploads_audio.load(Ordering::Relaxed),
            media_uploaded_bytes: telemetry.media_uploaded_bytes.load(Ordering::Relaxed),
            focus_mode_activations: telemetry.focus_mode_activations.load(Ordering::Relaxed),
            poll_mode_activations: telemetry.poll_mode_activations.load(Ordering::Relaxed),
            config_exports_redacted: telemetry.config_exports_redacted.load(Ordering::Relaxed),
            config_exports_encrypted: telemetry.config_exports_encrypted.load(Ordering::Relaxed),
        }
    }

    fn delta_since(&self, previous: &Self) -> Self {
        Self {
            streams_started: self
                .streams_started
                .saturating_sub(previous.streams_started),
            stream_duration_secs: self
                .stream_duration_secs
                .saturating_sub(previous.stream_duration_secs),
            errors_count: self.errors_count.saturating_sub(previous.errors_count),
            warnings_count: self.warnings_count.saturating_sub(previous.warnings_count),
            webhooks_received: self
                .webhooks_received
                .saturating_sub(previous.webhooks_received),
            webhooks_rejected: self
                .webhooks_rejected
                .saturating_sub(previous.webhooks_rejected),
            automations_executed: self
                .automations_executed
                .saturating_sub(previous.automations_executed),
            automations_failed: self
                .automations_failed
                .saturating_sub(previous.automations_failed),
            chat_messages_received: self
                .chat_messages_received
                .saturating_sub(previous.chat_messages_received),
            media_uploads_image: self
                .media_uploads_image
                .saturating_sub(previous.media_uploads_image),
            media_uploads_video: self
                .media_uploads_video
                .saturating_sub(previous.media_uploads_video),
            media_uploads_audio: self
                .media_uploads_audio
                .saturating_sub(previous.media_uploads_audio),
            media_uploaded_bytes: self
                .media_uploaded_bytes
                .saturating_sub(previous.media_uploaded_bytes),
            focus_mode_activations: self
                .focus_mode_activations
                .saturating_sub(previous.focus_mode_activations),
            poll_mode_activations: self
                .poll_mode_activations
                .saturating_sub(previous.poll_mode_activations),
            config_exports_redacted: self
                .config_exports_redacted
                .saturating_sub(previous.config_exports_redacted),
            config_exports_encrypted: self
                .config_exports_encrypted
                .saturating_sub(previous.config_exports_encrypted),
        }
    }
}

#[derive(Debug, Serialize)]
struct PostHogCapturePayload<'a> {
    api_key: &'a str,
    event: &'a str,
    distinct_id: &'a str,
    properties: TelemetryProperties,
}

#[derive(Debug, Serialize)]
struct TelemetryProperties {
    #[serde(rename = "$ip")]
    ip: Option<&'static str>,
    #[serde(rename = "$process_person_profile")]
    process_person_profile: bool,
    app_version: &'static str,
    os: &'static str,
    arch: &'static str,
    uptime_secs: u64,
    // Config snapshot
    targets_total: usize,
    targets_enabled: usize,
    srt_enabled: bool,
    chat_queue_enabled: bool,
    chat_twitch_configured: bool,
    chat_youtube_enabled: bool,
    chat_x_webhook_enabled: bool,
    chat_kick_webhook_enabled: bool,
    // Automation & media library snapshot
    automations_total: usize,
    automations_enabled: usize,
    automations_chat_count: usize,
    automations_webhook_count: usize,
    media_total_count: usize,
    media_image_count: usize,
    media_video_count: usize,
    media_audio_count: usize,
    // Period deltas
    streams_started: u64,
    stream_duration_secs: u64,
    errors_count: u64,
    warnings_count: u64,
    webhooks_received: u64,
    webhooks_rejected: u64,
    automations_executed: u64,
    automations_failed: u64,
    chat_messages_received: u64,
    media_uploads_image: u64,
    media_uploads_video: u64,
    media_uploads_audio: u64,
    media_uploaded_bytes: u64,
    focus_mode_activations: u64,
    poll_mode_activations: u64,
    config_exports_redacted: u64,
    config_exports_encrypted: u64,
}

async fn build_properties(
    telemetry: &Telemetry,
    config_handle: &ConfigHandle,
    deltas: CumulativeTotals,
) -> TelemetryProperties {
    let config = config_handle.get();
    let db = config_handle.database();

    let (automations_total, automations_enabled, automations_chat_count, automations_webhook_count) =
        match automations::export_all(db).await {
            Ok(items) => {
                let total = items.len();
                let enabled = items.iter().filter(|a| a.enabled).count();
                let chat = items
                    .iter()
                    .filter(|a| a.trigger == AutomationTrigger::Chat)
                    .count();
                let webhook = items
                    .iter()
                    .filter(|a| a.trigger == AutomationTrigger::Webhook)
                    .count();
                (total, enabled, chat, webhook)
            }
            Err(_) => (0, 0, 0, 0),
        };

    let (media_total_count, media_image_count, media_video_count, media_audio_count) =
        match alerts::list(db).await {
            Ok(items) => {
                let total = items.len();
                let image = items
                    .iter()
                    .filter(|m| m.content_type.starts_with("image/"))
                    .count();
                let video = items
                    .iter()
                    .filter(|m| m.content_type.starts_with("video/"))
                    .count();
                let audio = items
                    .iter()
                    .filter(|m| m.content_type.starts_with("audio/"))
                    .count();
                (total, image, video, audio)
            }
            Err(_) => (0, 0, 0, 0),
        };

    TelemetryProperties {
        ip: None,
        process_person_profile: false,
        app_version: env!("CARGO_PKG_VERSION"),
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        uptime_secs: telemetry.started_at.elapsed().as_secs(),
        targets_total: config.targets.len(),
        targets_enabled: config.targets.iter().filter(|t| t.enabled).count(),
        srt_enabled: config.server.srt_enabled,
        chat_queue_enabled: config.chat.queue_mode,
        chat_twitch_configured: config
            .chat
            .twitch_channel
            .as_deref()
            .is_some_and(|c| !c.trim().is_empty()),
        chat_youtube_enabled: config.chat.youtube_polling_enabled,
        chat_x_webhook_enabled: config.chat.x_webhook_enabled,
        chat_kick_webhook_enabled: config.chat.kick_webhook_enabled,
        automations_total,
        automations_enabled,
        automations_chat_count,
        automations_webhook_count,
        media_total_count,
        media_image_count,
        media_video_count,
        media_audio_count,
        streams_started: deltas.streams_started,
        stream_duration_secs: deltas.stream_duration_secs,
        errors_count: deltas.errors_count,
        warnings_count: deltas.warnings_count,
        webhooks_received: deltas.webhooks_received,
        webhooks_rejected: deltas.webhooks_rejected,
        automations_executed: deltas.automations_executed,
        automations_failed: deltas.automations_failed,
        chat_messages_received: deltas.chat_messages_received,
        media_uploads_image: deltas.media_uploads_image,
        media_uploads_video: deltas.media_uploads_video,
        media_uploads_audio: deltas.media_uploads_audio,
        media_uploaded_bytes: deltas.media_uploaded_bytes,
        focus_mode_activations: deltas.focus_mode_activations,
        poll_mode_activations: deltas.poll_mode_activations,
        config_exports_redacted: deltas.config_exports_redacted,
        config_exports_encrypted: deltas.config_exports_encrypted,
    }
}

async fn send_event(
    telemetry: &Telemetry,
    config_handle: &ConfigHandle,
    metrics: &Metrics,
    http_client: &Client,
    posthog: &PostHogConfig,
    event_name: &str,
    last_reported: &mut CumulativeTotals,
) -> bool {
    if !config_handle.get().server.telemetry_enabled {
        return false;
    }

    let current = CumulativeTotals::snapshot(telemetry, metrics);
    let deltas = current.delta_since(last_reported);
    let properties = build_properties(telemetry, config_handle, deltas).await;
    let payload = PostHogCapturePayload {
        api_key: &posthog.api_key,
        event: event_name,
        distinct_id: telemetry.installation_id(),
        properties,
    };

    match http_client
        .post(posthog.capture_url())
        .timeout(REQUEST_TIMEOUT)
        .json(&payload)
        .send()
        .await
    {
        Ok(response) if response.status().is_success() => {
            *last_reported = current;
            tracing::debug!(event = event_name, "Sent anonymous telemetry event");
            true
        }
        Ok(response) => {
            tracing::debug!(
                event = event_name,
                status = %response.status(),
                "Telemetry endpoint returned non-success status"
            );
            false
        }
        Err(error) => {
            tracing::debug!(event = event_name, %error, "Failed to send telemetry event");
            false
        }
    }
}

async fn wait_for_shutdown(shutdown_rx: &mut watch::Receiver<bool>) -> bool {
    shutdown_rx.wait_for(|&shutdown| shutdown).await.is_ok()
}

#[allow(clippy::too_many_arguments)]
async fn run_reporter_loop(
    telemetry: Arc<Telemetry>,
    config_handle: ConfigHandle,
    metrics: Arc<Metrics>,
    http_client: Client,
    posthog: PostHogConfig,
    startup_delay: Duration,
    interval: Duration,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut last_reported = CumulativeTotals::default();

    tokio::select! {
        biased;
        should_flush = wait_for_shutdown(&mut shutdown_rx) => {
            if should_flush {
                send_event(
                    &telemetry,
                    &config_handle,
                    &metrics,
                    &http_client,
                    &posthog,
                    "instance_shutdown",
                    &mut last_reported,
                )
                .await;
            }
            return;
        }
        _ = tokio::time::sleep(startup_delay) => {
            send_event(
                &telemetry,
                &config_handle,
                &metrics,
                &http_client,
                &posthog,
                "instance_started",
                &mut last_reported,
            )
            .await;
        }
    }

    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Consume the immediate first tick so the first heartbeat waits `interval`.
    ticker.tick().await;

    loop {
        tokio::select! {
            biased;
            should_flush = wait_for_shutdown(&mut shutdown_rx) => {
                if should_flush {
                    send_event(
                        &telemetry,
                        &config_handle,
                        &metrics,
                        &http_client,
                        &posthog,
                        "instance_shutdown",
                        &mut last_reported,
                    )
                    .await;
                }
                return;
            }
            _ = ticker.tick() => {
                send_event(
                    &telemetry,
                    &config_handle,
                    &metrics,
                    &http_client,
                    &posthog,
                    "instance_heartbeat",
                    &mut last_reported,
                )
                .await;
            }
        }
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

    let installation_id = generate_uuid_v4()?;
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

fn generate_uuid_v4() -> Result<String> {
    let mut bytes = [0u8; 16];
    aws_lc_rs::rand::fill(&mut bytes).context("Failed to generate random installation ID")?;
    // Set RFC 4122 UUID version 4 and variant bits.
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_db_path(prefix: &str) -> std::path::PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rtmp-proxy-{prefix}-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("config.sqlite3")
    }

    #[test]
    fn uuid_v4_has_valid_format_and_bits() {
        let id = generate_uuid_v4().unwrap();
        assert_eq!(id.len(), 36);
        let parts: Vec<&str> = id.split('-').collect();
        assert_eq!(parts.len(), 5);
        assert_eq!(parts[0].len(), 8);
        assert_eq!(parts[1].len(), 4);
        assert_eq!(parts[2].len(), 4);
        assert_eq!(parts[3].len(), 4);
        assert_eq!(parts[4].len(), 12);
        assert!(parts[2].starts_with('4'));
        assert!(matches!(
            parts[3].chars().next(),
            Some('8' | '9' | 'a' | 'b')
        ));
        assert_ne!(id, generate_uuid_v4().unwrap());
    }

    #[tokio::test]
    async fn installation_id_persists_across_reloads_and_excludes_config_export() {
        let db_path = temp_db_path("telemetry-id");
        let db = crate::db::connect(&db_path).await.unwrap();
        crate::db::run_migrations(&db).await.unwrap();
        let (config_handle, _) = ConfigHandle::open_with_database(&db_path, db.clone())
            .await
            .unwrap();

        let first = Telemetry::load_or_create(&db).await.unwrap();
        let second = Telemetry::load_or_create(&db).await.unwrap();
        assert_eq!(first.installation_id(), second.installation_id());

        let exported = config_handle.export_json().await.unwrap();
        assert!(!exported.contains(first.installation_id()));

        std::fs::remove_dir_all(db_path.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn properties_reflect_snapshots_and_deltas() {
        let db_path = temp_db_path("telemetry-props");
        let db = crate::db::connect(&db_path).await.unwrap();
        crate::db::run_migrations(&db).await.unwrap();
        let (config_handle, _) = ConfigHandle::open_with_database(&db_path, db.clone())
            .await
            .unwrap();

        let telemetry = Telemetry::load_or_create(&db).await.unwrap();
        let metrics = Metrics::default();

        telemetry.record_stream_started();
        telemetry.record_stream_duration(Duration::from_secs(125));
        telemetry.record_focus_mode_activated();
        telemetry.record_poll_mode_activated();
        telemetry.record_media_upload("image/png", 2048);
        telemetry.record_media_upload("video/mp4", 4096);
        telemetry.record_media_upload("audio/mpeg", 1024);
        telemetry.record_config_export_redacted();
        telemetry.record_config_export_encrypted();
        metrics.add_webhooks_received(7);
        metrics.add_webhooks_rejected(2);
        metrics.add_automations_executed(5);
        metrics.add_automations_failed(1);
        metrics.add_chat_messages_received(42);

        let baseline = CumulativeTotals::default();
        let current = CumulativeTotals::snapshot(&telemetry, &metrics);
        let deltas = current.delta_since(&baseline);
        let props = build_properties(&telemetry, &config_handle, deltas).await;

        assert_eq!(props.streams_started, 1);
        assert_eq!(props.stream_duration_secs, 125);
        assert_eq!(props.focus_mode_activations, 1);
        assert_eq!(props.poll_mode_activations, 1);
        assert_eq!(props.media_uploads_image, 1);
        assert_eq!(props.media_uploads_video, 1);
        assert_eq!(props.media_uploads_audio, 1);
        assert_eq!(props.media_uploaded_bytes, 7168);
        assert_eq!(props.config_exports_redacted, 1);
        assert_eq!(props.config_exports_encrypted, 1);
        assert_eq!(props.webhooks_received, 7);
        assert_eq!(props.webhooks_rejected, 2);
        assert_eq!(props.automations_executed, 5);
        assert_eq!(props.automations_failed, 1);
        assert_eq!(props.chat_messages_received, 42);
        assert!(props.chat_queue_enabled);
        assert_eq!(props.ip, None);
        assert!(!props.process_person_profile);

        // Next delta after advancing baseline should be zero.
        let next_deltas = current.delta_since(&current);
        assert_eq!(next_deltas.streams_started, 0);
        assert_eq!(next_deltas.chat_messages_received, 0);

        std::fs::remove_dir_all(db_path.parent().unwrap()).unwrap();
    }

    async fn spawn_mock_posthog() -> (
        String,
        tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();

        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let header_end;
                    loop {
                        let n = socket.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = pos + 4;
                            break;
                        }
                    }

                    let headers = String::from_utf8_lossy(&buf[..header_end]);
                    let content_length = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            if name.eq_ignore_ascii_case("content-length") {
                                value.trim().parse::<usize>().ok()
                            } else {
                                None
                            }
                        })
                        .unwrap_or(0);

                    while buf.len() < header_end + content_length {
                        let n = socket.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }

                    if let Ok(json) = serde_json::from_slice::<serde_json::Value>(
                        &buf[header_end..header_end + content_length],
                    ) {
                        let _ = tx.send(json);
                    }

                    let _ = socket
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                        )
                        .await;
                });
            }
        });

        (format!("http://{addr}"), rx)
    }

    #[tokio::test]
    async fn shutdown_flushes_pending_deltas() {
        let db_path = temp_db_path("telemetry-shutdown");
        let db = crate::db::connect(&db_path).await.unwrap();
        crate::db::run_migrations(&db).await.unwrap();
        let (config_handle, _) = ConfigHandle::open_with_database(&db_path, db.clone())
            .await
            .unwrap();

        let (host, mut rx) = spawn_mock_posthog().await;
        let telemetry = Telemetry::load_or_create(&db).await.unwrap();
        let metrics = Arc::new(Metrics::default());

        telemetry.spawn_reporter_with_config(
            config_handle,
            Arc::clone(&metrics),
            Client::new(),
            PostHogConfig {
                api_key: "phc_test_key".into(),
                host,
            },
            Duration::from_millis(10),
            Duration::from_secs(3600),
        );

        let started = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("timed out waiting for instance_started")
            .expect("channel closed");
        assert_eq!(started["event"], "instance_started");
        assert_eq!(started["properties"]["streams_started"], 0);

        telemetry.record_stream_started();
        telemetry.record_stream_started();
        telemetry.record_config_export_redacted();
        metrics.add_chat_messages_received(19);

        telemetry.shutdown().await;

        let shutdown = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("timed out waiting for instance_shutdown")
            .expect("channel closed");
        assert_eq!(shutdown["event"], "instance_shutdown");
        assert_eq!(shutdown["api_key"], "phc_test_key");
        assert_eq!(shutdown["properties"]["streams_started"], 2);
        assert_eq!(shutdown["properties"]["config_exports_redacted"], 1);
        assert_eq!(shutdown["properties"]["chat_messages_received"], 19);

        // Second shutdown call is a safe no-op.
        telemetry.shutdown().await;

        std::fs::remove_dir_all(db_path.parent().unwrap()).unwrap();
    }
}
