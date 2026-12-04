//! Anonymous, opt-out product telemetry sent to PostHog.
//!
//! No PII, secrets, URLs, stream keys, usernames, chat text, or raw error
//! messages are ever collected. Each telemetry category (environment, feature
//! usage, and error categories) can be individually toggled in Settings.

use crate::chat::automations::{self, alerts};
use crate::config::{ConfigHandle, StoredConfig};
use crate::metrics::Metrics;
use anyhow::{Context, Result};
use parking_lot::Mutex;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;

const TELEMETRY_STATE_ROW_ID: i64 = 2;
const POSTHOG_API_KEY: &str = "phc_yokFA6NnkVGodYwM62zFALUt2YQrHuTmaH6wPEsGW8kq";
const POSTHOG_HOST: &str = "https://us.i.posthog.com";

const STARTUP_DELAY: Duration = Duration::from_secs(30);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(12 * 60 * 60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_FLUSH_TIMEOUT: Duration = Duration::from_secs(6);
const FFMPEG_VERSION_TIMEOUT: Duration = Duration::from_secs(2);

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

impl Default for PostHogConfig {
    fn default() -> Self {
        Self {
            api_key: POSTHOG_API_KEY.to_owned(),
            host: POSTHOG_HOST.to_owned(),
        }
    }
}

impl PostHogConfig {
    pub fn capture_url(&self) -> String {
        format!("{}/capture/", self.host.trim_end_matches('/'))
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

    pub fn record_chat_error(&self) {
        self.chat_errors.fetch_add(1, Ordering::Relaxed);
    }

    /// Spawns the background PostHog heartbeat reporter task.
    /// Does nothing if telemetry is disabled via `DO_NOT_TRACK` or `RTMP_MANAGER_TELEMETRY`.
    pub fn spawn_reporter(
        self: &Arc<Self>,
        config_handle: ConfigHandle,
        metrics: Arc<Metrics>,
        http_client: Client,
    ) {
        if env_opted_out() {
            tracing::info!("Telemetry disabled by environment variable");
            return;
        }

        let posthog = PostHogConfig::default();
        tracing::debug!(host = %posthog.host, "Starting anonymous telemetry reporter");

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
            alerts_overlay_connections: telemetry.alerts_overlay_connections.load(Ordering::Relaxed),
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

#[derive(Debug, Serialize)]
struct PostHogCapturePayload<'a> {
    api_key: &'a str,
    event: &'a str,
    distinct_id: &'a str,
    properties: TelemetryProperties,
}

#[derive(Debug, Serialize)]
struct TelemetryProperties {
    #[serde(rename = "$geoip_disable")]
    geoip_disable: bool,
    #[serde(rename = "$process_person_profile")]
    process_person_profile: bool,
    app_version: &'static str,

    // Environment (toggled via `server.telemetry_environment`)
    #[serde(skip_serializing_if = "Option::is_none")]
    os: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    arch: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ffmpeg_major_version: Option<String>,

    // Feature usage (toggled via `server.telemetry_usage`)
    #[serde(skip_serializing_if = "Option::is_none")]
    streams_started: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    targets_enabled: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    automations_enabled: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    automations_executed: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    media_total_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chat_overlay_connected: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    alerts_overlay_connected: Option<bool>,

    // Error categories (toggled via `server.telemetry_errors`)
    #[serde(skip_serializing_if = "Option::is_none")]
    relay_failures: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    preview_failures: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    automations_failed: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chat_errors: Option<u64>,
}

async fn build_properties(
    telemetry: &Telemetry,
    config_handle: &ConfigHandle,
    deltas: CumulativeTotals,
) -> TelemetryProperties {
    let config = config_handle.get();
    let include_environment = config.server.telemetry_environment;
    let include_usage = config.server.telemetry_usage;
    let include_errors = config.server.telemetry_errors;

    let (automations_enabled, media_total_count) = if include_usage {
        let db = config_handle.database();
        let automations_enabled = automations::export_all(db)
            .await
            .map(|items| items.iter().filter(|a| a.enabled).count())
            .unwrap_or(0);
        let media_total_count = alerts::list(db)
            .await
            .map(|items| items.len())
            .unwrap_or(0);
        (Some(automations_enabled), Some(media_total_count))
    } else {
        (None, None)
    };

    TelemetryProperties {
        geoip_disable: true,
        process_person_profile: false,
        app_version: env!("CARGO_PKG_VERSION"),
        os: include_environment.then_some(std::env::consts::OS),
        arch: include_environment.then_some(std::env::consts::ARCH),
        ffmpeg_major_version: include_environment.then(|| telemetry.ffmpeg_major_version.clone()),
        streams_started: include_usage.then_some(deltas.streams_started),
        targets_enabled: include_usage
            .then(|| config.targets.iter().filter(|t| t.enabled).count()),
        automations_enabled,
        automations_executed: include_usage.then_some(deltas.automations_executed),
        media_total_count,
        chat_overlay_connected: include_usage.then_some(deltas.chat_overlay_connections > 0),
        alerts_overlay_connected: include_usage.then_some(deltas.alerts_overlay_connections > 0),
        relay_failures: include_errors.then_some(deltas.relay_failures),
        preview_failures: include_errors.then_some(deltas.preview_failures),
        automations_failed: include_errors.then_some(deltas.automations_failed),
        chat_errors: include_errors
            .then_some(deltas.chat_errors.saturating_add(deltas.webhooks_rejected)),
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
        tracing::debug!(
            event = event_name,
            "Telemetry skipped: disabled in server settings"
        );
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

    #[test]
    fn parses_ffmpeg_major_versions() {
        assert_eq!(
            parse_ffmpeg_major_version("ffmpeg version 7.1.1 Copyright (c) 2000-2024"),
            "7"
        );
        assert_eq!(
            parse_ffmpeg_major_version("ffmpeg version n6.1.2-1ubuntu1 Copyright"),
            "6"
        );
        assert_eq!(
            parse_ffmpeg_major_version("ffmpeg version N-117482-g1234567890 Copyright"),
            "git"
        );
        assert_eq!(parse_ffmpeg_major_version(""), "unknown");
        assert_eq!(parse_ffmpeg_major_version("unexpected output"), "unknown");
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
    async fn properties_reflect_snapshots_deltas_and_category_toggles() {
        let db_path = temp_db_path("telemetry-props");
        let db = crate::db::connect(&db_path).await.unwrap();
        crate::db::run_migrations(&db).await.unwrap();
        let (config_handle, _) = ConfigHandle::open_with_database(&db_path, db.clone())
            .await
            .unwrap();

        let telemetry = Telemetry::new("test-id".into(), "7".into());
        let metrics = Metrics::default();

        telemetry.record_stream_started();
        telemetry.record_chat_overlay_connected();
        telemetry.record_alerts_overlay_connected();
        telemetry.record_relay_failure();
        telemetry.record_preview_failure();
        telemetry.record_chat_error();
        metrics.add_webhooks_rejected(2);
        metrics.add_automations_executed(5);
        metrics.add_automations_failed(1);

        let baseline = CumulativeTotals::default();
        let current = CumulativeTotals::snapshot(&telemetry, &metrics);
        let deltas = current.delta_since(&baseline);
        let props = build_properties(&telemetry, &config_handle, deltas).await;

        assert!(props.geoip_disable);
        assert!(!props.process_person_profile);
        assert_eq!(props.os, Some(std::env::consts::OS));
        assert_eq!(props.arch, Some(std::env::consts::ARCH));
        assert_eq!(props.ffmpeg_major_version.as_deref(), Some("7"));
        let json = serde_json::to_value(&props).unwrap();
        assert!(!json.as_object().unwrap().contains_key("in_container"));
        assert_eq!(props.streams_started, Some(1));
        assert_eq!(props.automations_executed, Some(5));
        assert_eq!(props.chat_overlay_connected, Some(true));
        assert_eq!(props.alerts_overlay_connected, Some(true));
        assert_eq!(props.relay_failures, Some(1));
        assert_eq!(props.preview_failures, Some(1));
        assert_eq!(props.automations_failed, Some(1));
        assert_eq!(props.chat_errors, Some(3));

        // Disabling individual categories omits those keys from the serialized JSON.
        let mut updated = (*config_handle.get()).clone();
        updated.server.telemetry_environment = false;
        updated.server.telemetry_usage = false;
        updated.server.telemetry_errors = false;
        config_handle
            .import(&serde_json::to_vec(&updated).unwrap())
            .await
            .unwrap();

        let minimal = build_properties(&telemetry, &config_handle, deltas).await;
        let json = serde_json::to_value(&minimal).unwrap();
        let obj = json.as_object().unwrap();
        assert_eq!(obj.len(), 3);
        assert_eq!(obj.get("$geoip_disable"), Some(&serde_json::json!(true)));
        assert_eq!(
            obj.get("$process_person_profile"),
            Some(&serde_json::json!(false))
        );
        assert!(obj.contains_key("app_version"));
        assert!(!obj.contains_key("os"));
        assert!(!obj.contains_key("streams_started"));
        assert!(!obj.contains_key("relay_failures"));

        // Next delta after advancing baseline should be zero.
        let next_deltas = current.delta_since(&current);
        assert_eq!(next_deltas.streams_started, 0);
        assert_eq!(next_deltas.relay_failures, 0);
        assert_eq!(next_deltas.chat_errors, 0);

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
        assert_eq!(started["properties"]["$geoip_disable"], true);

        telemetry.record_stream_started();
        telemetry.record_stream_started();
        telemetry.record_relay_failure();
        telemetry.record_chat_overlay_connected();

        telemetry.shutdown().await;

        let shutdown = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("timed out waiting for instance_shutdown")
            .expect("channel closed");
        assert_eq!(shutdown["event"], "instance_shutdown");
        assert_eq!(shutdown["api_key"], "phc_test_key");
        assert_eq!(shutdown["properties"]["streams_started"], 2);
        assert_eq!(shutdown["properties"]["relay_failures"], 1);
        assert_eq!(shutdown["properties"]["chat_overlay_connected"], true);
        assert_eq!(shutdown["properties"]["alerts_overlay_connected"], false);

        // Second shutdown call is a safe no-op.
        telemetry.shutdown().await;

        std::fs::remove_dir_all(db_path.parent().unwrap()).unwrap();
    }
}
