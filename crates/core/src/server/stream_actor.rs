use crate::chat::ChatHandle;
use crate::chat::automations::InternalEvent;
use crate::config::{
    AppConfig, ConfigHandle, MAX_TARGET_COUNT, MAX_TEST_STREAM_DURATION_SECS, TargetConfig,
};
use crate::metrics::Metrics;
use crate::server::preview::{
    StreamState, StreamStatus, create_preview_dir, valid_preview_file_name,
};
use crate::server::relay::{RelayProcess, cancel_relays, run_direct_test, spawn_relay};
use crate::telemetry::Telemetry;
use crate::util::{now_unix_ms, now_unix_secs, redact_secrets};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Child;
use tokio::sync::{mpsc, oneshot, watch};

const DAY_SECONDS: u64 = 86_400;
const MAX_CONSECUTIVE_PREVIEW_RESTART_FAILURES: u8 = 5;

#[derive(Debug, toasty::Model)]
#[table = "notification_state"]
struct StoredBroadcastHistory {
    #[key]
    id: i64,
    data: String,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
enum BroadcastHistory {
    #[default]
    NeverPublished,
    Publishing,
    Ended {
        at: u64,
        #[serde(default)]
        last_inactive_day: u64,
    },
}

/// Tracks whether the in-memory `BroadcastHistory` has been persisted to SQLite.
enum HistoryPersistence {
    Clean(BroadcastHistory),
    Dirty(BroadcastHistory),
}

impl HistoryPersistence {
    fn history(&self) -> &BroadcastHistory {
        match self {
            Self::Clean(history) | Self::Dirty(history) => history,
        }
    }
}

struct BroadcastHistoryTracker {
    database: toasty::Db,
    state: HistoryPersistence,
}

impl BroadcastHistoryTracker {
    async fn load(mut database: toasty::Db) -> Result<Self> {
        let record =
            StoredBroadcastHistory::filter(StoredBroadcastHistory::fields().id().eq(1_i64))
                .first()
                .exec(&mut database)
                .await?;
        let history: BroadcastHistory = match record {
            Some(record) => serde_json::from_str(&record.data).unwrap_or_default(),
            None => BroadcastHistory::default(),
        };
        let state = if matches!(history, BroadcastHistory::Publishing) {
            HistoryPersistence::Dirty(BroadcastHistory::Ended {
                at: now_unix_secs(),
                last_inactive_day: 0,
            })
        } else {
            HistoryPersistence::Clean(history)
        };
        let mut tracker = Self { database, state };
        tracker.flush().await;
        Ok(tracker)
    }

    async fn started(&mut self) {
        self.state = HistoryPersistence::Dirty(BroadcastHistory::Publishing);
        self.flush().await;
    }

    async fn ended(&mut self) -> u64 {
        let at = now_unix_secs();
        self.state = HistoryPersistence::Dirty(BroadcastHistory::Ended {
            at,
            last_inactive_day: 0,
        });
        self.flush().await;
        at
    }

    async fn claim_inactivity(&mut self) -> Option<InternalEvent> {
        if !self.flush().await {
            return None;
        }
        let now = now_unix_secs();
        let mut next = self.state.history().clone();
        let BroadcastHistory::Ended {
            at,
            last_inactive_day,
        } = &mut next
        else {
            return None;
        };
        let days = now.saturating_sub(*at) / DAY_SECONDS;
        if days == 0 || days <= *last_inactive_day {
            return None;
        }
        let ended_at = *at;
        *last_inactive_day = days;
        match self.save(&next).await {
            Ok(()) => {
                self.state = HistoryPersistence::Clean(next);
                Some(InternalEvent::new(
                    "stream.inactive",
                    format!("stream.inactive:{ended_at}:{days}"),
                    serde_json::json!({
                        "days": days,
                        "last_ended_at": ended_at,
                    }),
                ))
            }
            Err(error) => {
                tracing::warn!(%error, "Failed to save broadcast inactivity state");
                None
            }
        }
    }

    async fn flush(&mut self) -> bool {
        if let HistoryPersistence::Dirty(history) = &self.state {
            if let Err(error) = self.save(history).await {
                tracing::warn!(%error, "Failed to save broadcast history");
                return false;
            }
            let history = history.clone();
            self.state = HistoryPersistence::Clean(history);
        }
        true
    }

    async fn save(&self, history: &BroadcastHistory) -> Result<()> {
        let data = serde_json::to_string(history)?;
        let mut database = self.database.clone();
        if let Some(mut record) =
            StoredBroadcastHistory::filter(StoredBroadcastHistory::fields().id().eq(1_i64))
                .first()
                .exec(&mut database)
                .await?
        {
            record.update().data(data).exec(&mut database).await?;
        } else {
            toasty::create!(StoredBroadcastHistory { id: 1, data })
                .exec(&mut database)
                .await?;
        }
        Ok(())
    }
}

/// Lifecycle of the local HLS preview FFmpeg process and its restart circuit-breaker.
enum PreviewHealth {
    /// Preview FFmpeg process is running; `consecutive_failures` is retained after a restart
    /// until `playlist_ready` observably becomes true.
    Running {
        process: Child,
        playlist_ready: bool,
        consecutive_failures: u8,
    },
    /// Preview failed to restart, but has not yet reached the circuit-breaker limit.
    Failed { consecutive_failures: u8 },
    /// Circuit-breaker tripped after `MAX_CONSECUTIVE_PREVIEW_RESTART_FAILURES` failures.
    Exhausted,
}

impl PreviewHealth {
    fn is_exhausted(&self) -> bool {
        matches!(self, Self::Exhausted)
    }

    fn take_process(&mut self) -> Option<Child> {
        match std::mem::replace(self, Self::Exhausted) {
            Self::Running { process, .. } => Some(process),
            other => {
                *self = other;
                None
            }
        }
    }
}

/// Whether the staged stream is only previewing locally or actively relaying to external targets.
enum PublishState {
    Staged,
    Live { relays: Vec<RelayProcess> },
}

impl PublishState {
    fn is_live(&self) -> bool {
        matches!(self, Self::Live { .. })
    }

    fn stop(&mut self) -> Option<Vec<RelayProcess>> {
        match std::mem::replace(self, Self::Staged) {
            Self::Live { relays } => Some(relays),
            Self::Staged => None,
        }
    }
}

struct StagedStream {
    stream_key: String,
    preview: PreviewHealth,
    publish: PublishState,
}

pub enum StreamCommand {
    StageStream {
        stream_key: String,
        respond_to: oneshot::Sender<Result<()>>,
    },
    PublishStagedStream {
        respond_to: oneshot::Sender<Result<()>>,
    },
    StopPublishing {
        respond_to: oneshot::Sender<Result<()>>,
    },
    EndStream {
        stream_key: String,
        respond_to: Option<oneshot::Sender<()>>,
    },
}

pub type PreviewSpawner = Arc<dyn Fn(u16, &str, &Path) -> Result<Child> + Send + Sync>;

/// Actor exclusively managing HLS preview FFmpeg processes, RTMP target relays, and lifecycle state.
pub struct StreamActor {
    preview_dir: PathBuf,
    staged: Option<StagedStream>,
    listen_port: u16,
    metrics: Arc<Metrics>,
    telemetry: Arc<Telemetry>,
    history: BroadcastHistoryTracker,
    chat: ChatHandle,
    config_rx: watch::Receiver<Arc<AppConfig>>,
    status_tx: watch::Sender<StreamStatus>,
    preview_spawner: PreviewSpawner,
}

impl StreamActor {
    pub async fn run(mut self, mut receiver: mpsc::Receiver<StreamCommand>) {
        let mut status_check = Box::pin(tokio::time::sleep(Duration::from_secs(5)));

        let mut inactivity_check = tokio::time::interval(Duration::from_secs(30));
        inactivity_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = inactivity_check.tick() => {
                    if let Some(event) = self.history.claim_inactivity().await {
                        self.emit_internal_event(event);
                    }
                }
                _ = &mut status_check => {
                    self.check_preview_process_health().await;
                    status_check.as_mut().reset(
                        tokio::time::Instant::now() + self.preview_health_check_interval(),
                    );
                }
                cmd = receiver.recv() => {
                    let Some(cmd) = cmd else {
                        break;
                    };
                    match cmd {
                        StreamCommand::StageStream { stream_key, respond_to } => {
                            let res = self.handle_stage_stream(stream_key).await;
                            let _ = respond_to.send(res);
                        }
                        StreamCommand::PublishStagedStream { respond_to } => {
                            let res = self.handle_publish_staged().await;
                            let _ = respond_to.send(res);
                        }
                        StreamCommand::StopPublishing { respond_to } => {
                            let res = self.handle_stop_publishing().await;
                            let _ = respond_to.send(res);
                        }
                        StreamCommand::EndStream { stream_key, respond_to } => {
                            self.handle_end_stream(&stream_key).await;
                            if let Some(respond_to) = respond_to {
                                let _ = respond_to.send(());
                            }
                        }
                    }
                    // Don't reset the health timer here: a flooded command
                    // channel must not starve preview health checks.
                }
            }
        }

        self.cleanup().await;
    }

    async fn check_preview_process_health(&mut self) {
        let Some(stream) = self.staged.as_mut() else {
            return;
        };

        let failure_count = match &mut stream.preview {
            PreviewHealth::Exhausted => return,
            PreviewHealth::Failed {
                consecutive_failures,
            } => Some(*consecutive_failures),
            PreviewHealth::Running {
                process,
                consecutive_failures,
                ..
            } => {
                let will_retry = *consecutive_failures < MAX_CONSECUTIVE_PREVIEW_RESTART_FAILURES;
                match process.try_wait() {
                    Ok(Some(status)) => {
                        if will_retry {
                            tracing::error!(%status, "HLS preview process stopped; restarting it");
                        } else {
                            tracing::error!(%status, "HLS preview process stopped");
                        }
                        Some(*consecutive_failures)
                    }
                    Err(error) => {
                        tracing::error!(%error, "Failed to inspect HLS preview process");
                        Some(*consecutive_failures)
                    }
                    Ok(None) => None,
                }
            }
        };

        if let Some(failures) = failure_count {
            self.telemetry.record_preview_failure();
            let stream_key = stream.stream_key.clone();

            // Reap any exited child before giving up or spawning a replacement.
            if let Some(mut exited_process) = stream.preview.take_process() {
                let _ = tokio::time::timeout(Duration::from_secs(2), exited_process.wait()).await;
            }
            stream.preview = PreviewHealth::Failed {
                consecutive_failures: failures,
            };
            self.clear_preview_files().await;

            // Circuit-breaker: don't spawn-bomb ffmpeg forever on permanent errors or early exits.
            if failures >= MAX_CONSECUTIVE_PREVIEW_RESTART_FAILURES {
                if let Some(stream) = self.staged.as_mut() {
                    stream.preview = PreviewHealth::Exhausted;
                }
                tracing::error!(
                    "HLS preview restart failed {MAX_CONSECUTIVE_PREVIEW_RESTART_FAILURES} times; giving up until next stage"
                );
                self.update_status();
                return;
            }

            let next_failures = failures.saturating_add(1);
            match (self.preview_spawner)(self.listen_port, &stream_key, &self.preview_dir) {
                Ok(process) => {
                    if let Some(stream) = self.staged.as_mut() {
                        // Retain the failure count until the replacement observably recovers.
                        stream.preview = PreviewHealth::Running {
                            process,
                            playlist_ready: false,
                            consecutive_failures: next_failures,
                        };
                    }
                    tracing::info!("Restarted HLS preview process");
                }
                Err(error) => {
                    tracing::error!(%error, "Failed to restart HLS preview process");
                    if let Some(stream) = self.staged.as_mut() {
                        if next_failures >= MAX_CONSECUTIVE_PREVIEW_RESTART_FAILURES {
                            stream.preview = PreviewHealth::Exhausted;
                            tracing::error!(
                                "HLS preview restart failed {MAX_CONSECUTIVE_PREVIEW_RESTART_FAILURES} times; giving up until next stage"
                            );
                        } else {
                            stream.preview = PreviewHealth::Failed {
                                consecutive_failures: next_failures,
                            };
                        }
                    }
                }
            }
        } else {
            // Refresh cached playlist existence without blocking `compute_status`.
            let playlist_ready = tokio::fs::try_exists(self.preview_dir.join("index.m3u8"))
                .await
                .unwrap_or(false);
            if let Some(stream) = self.staged.as_mut()
                && let PreviewHealth::Running {
                    playlist_ready: ready,
                    consecutive_failures,
                    ..
                } = &mut stream.preview
            {
                *ready = playlist_ready;
                if playlist_ready {
                    *consecutive_failures = 0;
                }
            }
        }
        self.update_status();
    }

    async fn clear_preview_files(&self) {
        let Ok(mut entries) = tokio::fs::read_dir(&self.preview_dir).await else {
            return;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name();
            if name.to_str().is_some_and(valid_preview_file_name)
                && let Err(error) = tokio::fs::remove_file(entry.path()).await
            {
                tracing::warn!(%error, "Failed to remove stale HLS preview file");
            }
        }
    }

    fn preview_health_check_interval(&self) -> Duration {
        if self
            .staged
            .as_ref()
            .is_some_and(|stream| !stream.preview.is_exhausted())
        {
            Duration::from_millis(500)
        } else {
            Duration::from_secs(5)
        }
    }

    fn compute_status(&self) -> StreamStatus {
        let state = match self.staged.as_ref() {
            None => StreamState::Offline,
            Some(stream) => match &stream.preview {
                PreviewHealth::Failed { .. } | PreviewHealth::Exhausted => {
                    StreamState::PreviewFailed
                }
                PreviewHealth::Running {
                    playlist_ready: false,
                    ..
                } => StreamState::Preparing,
                PreviewHealth::Running {
                    playlist_ready: true,
                    ..
                } => match stream.publish {
                    PublishState::Live { .. } => StreamState::Live,
                    PublishState::Staged => StreamState::PreviewReady,
                },
            },
        };
        StreamStatus { state }
    }

    fn update_status(&mut self) {
        let status = self.compute_status();
        if *self.status_tx.borrow() != status {
            self.status_tx.send_replace(status);
        }
    }

    async fn handle_stage_stream(&mut self, stream_key: String) -> Result<()> {
        if self.staged.is_some() {
            bail!("Another stream is already active");
        }
        create_preview_dir(&self.preview_dir).await?;

        let preview_process =
            match (self.preview_spawner)(self.listen_port, &stream_key, &self.preview_dir) {
                Ok(process) => process,
                Err(error) => {
                    self.telemetry.record_preview_failure();
                    return Err(error);
                }
            };

        // Best-effort initial playlist check; health loop refreshes it.
        let playlist_ready = tokio::fs::try_exists(self.preview_dir.join("index.m3u8"))
            .await
            .unwrap_or(false);
        self.staged = Some(StagedStream {
            stream_key,
            preview: PreviewHealth::Running {
                process: preview_process,
                playlist_ready,
                consecutive_failures: 0,
            },
            publish: PublishState::Staged,
        });

        self.update_status();
        tracing::info!("Stream staged with local HLS preview");
        Ok(())
    }

    async fn handle_publish_staged(&mut self) -> Result<()> {
        let stream = self
            .staged
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("No stream is currently staged"))?;
        if stream.publish.is_live() {
            bail!("The staged stream is already published");
        }
        self.telemetry.record_stream_started();
        let stream_key = stream.stream_key.clone();

        let config = self.config_rx.borrow().clone();
        let active_targets = config
            .targets
            .iter()
            .filter(|target| target.enabled)
            .cloned()
            .collect::<Vec<_>>();
        let source_url = format!("rtmp://127.0.0.1:{}/live/{stream_key}", self.listen_port);
        let mut relays = Vec::new();
        for target in &active_targets {
            relays.push(spawn_relay(
                Arc::clone(&self.metrics),
                Arc::clone(&self.telemetry),
                source_url.clone(),
                target.clone(),
            ));
        }

        if let Some(stream) = self.staged.as_mut() {
            stream.publish = PublishState::Live { relays };
        }
        self.update_status();

        self.history.started().await;
        let targets: Vec<serde_json::Value> = active_targets
            .iter()
            .map(|target| {
                serde_json::json!({
                    "name": target.name,
                    "public_url": target.public_url,
                })
            })
            .collect();
        self.emit_internal_event(InternalEvent::new(
            "stream.started",
            format!("stream.started:{}", now_unix_ms()),
            serde_json::json!({ "targets": targets }),
        ));

        tracing::info!("Staged stream published to enabled targets");
        Ok(())
    }

    fn emit_internal_event(&self, event: InternalEvent) {
        let chat = self.chat.clone();
        tokio::spawn(async move {
            if let Err(error) = chat.process_internal_event(event).await {
                tracing::warn!("Failed to process internal event automation: {error:#}");
            }
        });
    }

    async fn handle_stop_publishing(&mut self) -> Result<()> {
        let stream = self
            .staged
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("No stream is currently staged"))?;
        if let Some(relays) = stream.publish.stop() {
            let ended_at = self.history.ended().await;
            self.emit_internal_event(InternalEvent::new(
                "stream.ended",
                format!("stream.ended:{}", now_unix_ms()),
                serde_json::json!({ "ended_at": ended_at }),
            ));
            cancel_relays(relays).await;
        }

        self.update_status();
        tracing::info!("External publishing stopped; stream remains staged");
        Ok(())
    }

    async fn handle_end_stream(&mut self, stream_key: &str) {
        let is_current = self
            .staged
            .as_ref()
            .is_some_and(|stream| stream.stream_key == stream_key);
        if is_current {
            self.end_current_stream().await;
        }
    }

    async fn end_current_stream(&mut self) {
        if let Some(mut stream) = self.staged.take() {
            if let Some(relays) = stream.publish.stop() {
                let ended_at = self.history.ended().await;
                self.emit_internal_event(InternalEvent::new(
                    "stream.ended",
                    format!("stream.ended:{}", now_unix_ms()),
                    serde_json::json!({ "ended_at": ended_at }),
                ));
                cancel_relays(relays).await;
            }
            if let Some(mut preview_process) = stream.preview.take_process() {
                let _ = preview_process.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(5), preview_process.wait()).await;
            }
        }
        if let Err(error) = tokio::fs::remove_dir_all(&self.preview_dir).await
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "Failed to remove HLS preview files");
        }
        self.update_status();
    }

    async fn cleanup(&mut self) {
        if let Some(mut stream) = self.staged.take() {
            if let Some(relays) = stream.publish.stop() {
                let ended_at = self.history.ended().await;
                self.emit_internal_event(InternalEvent::new(
                    "stream.ended",
                    format!("stream.ended:{}", now_unix_ms()),
                    serde_json::json!({ "ended_at": ended_at }),
                ));
                cancel_relays(relays).await;
            }
            if let Some(mut preview_process) = stream.preview.take_process() {
                let _ = preview_process.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(5), preview_process.wait()).await;
            }
        }
        let _ = tokio::fs::remove_dir_all(&self.preview_dir).await;
    }

    #[doc(hidden)]
    #[allow(clippy::too_many_arguments)]
    pub async fn new_for_preview_bench(
        preview_dir: PathBuf,
        database: toasty::Db,
        metrics: Arc<Metrics>,
        telemetry: Arc<Telemetry>,
        chat: ChatHandle,
        config_rx: watch::Receiver<Arc<AppConfig>>,
        status_tx: watch::Sender<StreamStatus>,
        preview_spawner: PreviewSpawner,
    ) -> Result<Self> {
        let history = BroadcastHistoryTracker::load(database).await?;
        Ok(Self {
            preview_dir,
            staged: None,
            listen_port: 1935,
            metrics,
            telemetry,
            history,
            chat,
            config_rx,
            status_tx,
            preview_spawner,
        })
    }

    #[doc(hidden)]
    pub async fn stage_for_preview_bench(&mut self, stream_key: String) -> Result<()> {
        self.handle_stage_stream(stream_key).await
    }

    #[doc(hidden)]
    pub async fn tick_preview_health(&mut self) {
        self.check_preview_process_health().await;
    }

    #[doc(hidden)]
    pub async fn end_for_preview_bench(&mut self, stream_key: &str) {
        self.handle_end_stream(stream_key).await;
    }

    #[doc(hidden)]
    pub async fn kill_staged_preview_for_bench(&mut self) {
        if let Some(stream) = self.staged.as_mut()
            && let PreviewHealth::Running { process, .. } = &mut stream.preview
        {
            let _ = process.start_kill();
            let _ = process.wait().await;
        }
    }
}

fn spawn_preview_process(listen_port: u16, stream_key: &str, preview_dir: &Path) -> Result<Child> {
    const SEGMENT_SECONDS: &str = "2";

    let source_url = format!("rtmp://127.0.0.1:{listen_port}/live/{stream_key}");
    let playlist = preview_dir.join("index.m3u8");
    let segments = preview_dir.join("segment_%06d.ts");
    // The HLS muxer cuts on keyframes. Schedule them by time because the input frame rate varies.
    let keyframes = format!("expr:gte(t,n_forced*{SEGMENT_SECONDS})");
    let mut preview_process = tokio::process::Command::new("ffmpeg")
        .args([
            "-loglevel",
            "warning",
            "-i",
            &source_url,
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-tune",
            "zerolatency",
            "-force_key_frames",
            &keyframes,
            "-sc_threshold",
            "0",
            "-c:a",
            "aac",
            "-b:a",
            "128k",
            "-f",
            "hls",
            "-hls_time",
            SEGMENT_SECONDS,
            "-hls_list_size",
            "16",
            "-hls_flags",
            "delete_segments+append_list+omit_endlist+independent_segments",
            "-hls_segment_filename",
            &segments.to_string_lossy(),
            &playlist.to_string_lossy(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("Failed to start HLS preview FFmpeg")?;

    tracing::info!("HLS preview FFmpeg process started");

    if let Some(stderr) = preview_process.stderr.take() {
        let secrets = [source_url, stream_key.to_owned()];
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => {
                        let detail = redact_secrets(&line, &secrets);
                        let trimmed = detail.trim();
                        if !trimmed.is_empty() {
                            tracing::warn!(detail = %trimmed, "HLS preview FFmpeg diagnostic");
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        tracing::warn!(%error, "HLS preview FFmpeg stderr read error");
                        break;
                    }
                }
            }
        });
    }

    Ok(preview_process)
}

/// Lightweight, cloneable handle to the StreamActor for lock-free status reads and async operations.
#[derive(Clone)]
pub struct StreamHandle {
    sender: mpsc::Sender<StreamCommand>,
    status_rx: watch::Receiver<StreamStatus>,
    preview_dir: PathBuf,
    metrics: Arc<Metrics>,
    test_stream_running: Arc<AtomicBool>,
}

impl StreamHandle {
    pub async fn spawn(
        listen_port: u16,
        metrics: Arc<Metrics>,
        telemetry: Arc<Telemetry>,
        config: &ConfigHandle,
        chat: ChatHandle,
        status_tx: watch::Sender<StreamStatus>,
        status_rx: watch::Receiver<StreamStatus>,
    ) -> Result<Self> {
        let history = BroadcastHistoryTracker::load(config.database().clone()).await?;
        // `SystemTime` can fail on clock skew; fall back to a pid + random suffix
        // instead of failing server startup.
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_else(|_| {
                use std::collections::hash_map::DefaultHasher;
                use std::hash::{Hash, Hasher};
                let mut hasher = DefaultHasher::new();
                std::process::id().hash(&mut hasher);
                std::thread::current().id().hash(&mut hasher);
                hasher.finish() as u128
            });
        let preview_dir =
            std::env::temp_dir().join(format!("rtmp-manager-hls-{}-{unique}", std::process::id()));
        create_preview_dir(&preview_dir).await?;

        let (sender, receiver) = mpsc::channel(64);
        let test_stream_running = Arc::new(AtomicBool::new(false));

        let handle = Self {
            sender,
            status_rx,
            preview_dir: preview_dir.clone(),
            metrics: Arc::clone(&metrics),
            test_stream_running: Arc::clone(&test_stream_running),
        };

        let actor = StreamActor {
            preview_dir,
            staged: None,
            listen_port,
            metrics,
            telemetry,
            history,
            chat,
            config_rx: config.subscribe(),
            status_tx,
            preview_spawner: Arc::new(spawn_preview_process),
        };

        tokio::spawn(async move {
            actor.run(receiver).await;
            tracing::warn!("Stream actor exited");
        });

        Ok(handle)
    }

    pub async fn stage_stream(&self, stream_key: String) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.sender
            .send(StreamCommand::StageStream {
                stream_key,
                respond_to: tx,
            })
            .await
            .map_err(|_| anyhow::anyhow!("Stream actor stopped"))?;
        tokio::time::timeout(Duration::from_secs(10), rx)
            .await
            .context("Stream actor stage timed out")?
            .context("Stream actor dropped stage response")?
    }

    pub async fn publish_staged_stream(&self) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.sender
            .send(StreamCommand::PublishStagedStream { respond_to: tx })
            .await
            .map_err(|_| anyhow::anyhow!("Stream actor stopped"))?;
        tokio::time::timeout(Duration::from_secs(10), rx)
            .await
            .context("Stream actor publish timed out")?
            .context("Stream actor dropped publish response")?
    }

    pub async fn stop_publishing(&self) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.sender
            .send(StreamCommand::StopPublishing { respond_to: tx })
            .await
            .map_err(|_| anyhow::anyhow!("Stream actor stopped"))?;
        tokio::time::timeout(Duration::from_secs(10), rx)
            .await
            .context("Stream actor stop timed out")?
            .context("Stream actor dropped stop response")?
    }

    pub async fn end_stream(&self, stream_key: &str) {
        // Best-effort with timeout: never block RTMP disconnect on a full actor queue.
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            self.sender.send(StreamCommand::EndStream {
                stream_key: stream_key.to_string(),
                respond_to: None,
            }),
        )
        .await
        .map_err(|_| tracing::warn!("Timed out queueing EndStream for actor"));
    }

    pub fn run_test_stream(&self, duration_secs: u64, targets: Vec<TargetConfig>) -> Result<()> {
        anyhow::ensure!(
            (1..=MAX_TEST_STREAM_DURATION_SECS).contains(&duration_secs),
            "Test stream duration must be between 1 and {MAX_TEST_STREAM_DURATION_SECS} seconds"
        );
        anyhow::ensure!(
            !targets.is_empty() && targets.len() <= MAX_TARGET_COUNT,
            "Test stream must have between 1 and {MAX_TARGET_COUNT} targets"
        );
        if run_direct_test(
            Arc::clone(&self.metrics),
            Arc::clone(&self.test_stream_running),
            duration_secs,
            targets,
        ) {
            Ok(())
        } else {
            Err(anyhow::anyhow!("A test stream is already in progress"))
        }
    }

    /// Returns whether a direct test stream is currently in progress.
    pub fn is_test_stream_running(&self) -> bool {
        self.test_stream_running.load(Ordering::SeqCst)
    }

    /// Returns the current stream status instantly with zero locks.
    pub fn status(&self) -> StreamStatus {
        *self.status_rx.borrow()
    }

    /// Subscribes to stream status change events.
    pub fn subscribe_status(&self) -> watch::Receiver<StreamStatus> {
        self.status_rx.clone()
    }

    /// Returns an allowlisted preview file path for HTTP serving.
    pub fn preview_file(&self, name: &str) -> Option<PathBuf> {
        valid_preview_file_name(name).then(|| self.preview_dir.join(name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize};

    static NEXT_TEST_ID: AtomicU64 = AtomicU64::new(0);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(prefix: &str) -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system clock before UNIX_EPOCH")
                .as_nanos();
            let seq = NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "rtmp-stream-actor-test-{prefix}-{}-{unique}-{seq}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create test temp dir");
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct ActiveCounterGuard(Arc<AtomicUsize>);

    impl ActiveCounterGuard {
        fn new(counter: &Arc<AtomicUsize>) -> Self {
            counter.fetch_add(1, Ordering::SeqCst);
            Self(Arc::clone(counter))
        }
    }

    impl Drop for ActiveCounterGuard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    fn spawn_simulated_relays(
        count: usize,
        exit_delay: Duration,
        active_workers: &Arc<AtomicUsize>,
    ) -> Vec<RelayProcess> {
        (0..count)
            .map(|_| {
                let (cancel, mut cancel_rx) = watch::channel(false);
                let active_workers = Arc::clone(active_workers);
                let task = tokio::spawn(async move {
                    let _guard = ActiveCounterGuard::new(&active_workers);
                    let _ = cancel_rx.wait_for(|&cancelled| cancelled).await;
                    tokio::time::sleep(exit_delay).await;
                });
                RelayProcess { cancel, task }
            })
            .collect()
    }

    #[cfg(unix)]
    fn spawn_dummy_preview_process() -> Child {
        tokio::process::Command::new("sleep")
            .arg("60")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn dummy preview process")
    }

    async fn spawn_test_actor(
        dir: &Path,
        staged: Option<StagedStream>,
    ) -> (StreamHandle, tokio::task::JoinHandle<()>) {
        let db_path = dir.join("test.sqlite3");
        let database = crate::db::connect(&db_path)
            .await
            .expect("connect test sqlite db");
        crate::db::run_migrations(&database)
            .await
            .expect("run test db migrations");

        let history = BroadcastHistoryTracker::load(database.clone())
            .await
            .expect("load broadcast history");
        let metrics = Arc::new(Metrics::default());
        let telemetry = Arc::new(Telemetry::with_installation_id("test-actor".to_owned()));
        let (_, config_rx) = watch::channel(Arc::new(AppConfig::default()));
        let (status_tx, status_rx) = watch::channel(StreamStatus {
            state: StreamState::Live,
        });
        let chat = ChatHandle::spawn_with_database(
            database,
            1,
            15,
            reqwest::Client::new(),
            Arc::clone(&metrics),
            status_rx.clone(),
            config_rx.clone(),
        )
        .await
        .expect("spawn test chat handle");

        let preview_dir = dir.join("preview");
        create_preview_dir(&preview_dir)
            .await
            .expect("create preview dir");

        let (sender, receiver) = mpsc::channel(64);
        let handle = StreamHandle {
            sender,
            status_rx,
            preview_dir: preview_dir.clone(),
            metrics: Arc::clone(&metrics),
            test_stream_running: Arc::new(AtomicBool::new(false)),
        };

        let actor = StreamActor {
            preview_dir,
            staged,
            listen_port: 1935,
            metrics,
            telemetry,
            history,
            chat,
            config_rx,
            status_tx,
            preview_spawner: Arc::new(spawn_preview_process),
        };

        let actor_task = tokio::spawn(actor.run(receiver));
        (handle, actor_task)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_publishing_cancels_all_relays_concurrently() {
        let dir = TestDir::new("stop");
        let active_workers = Arc::new(AtomicUsize::new(0));
        let relays = spawn_simulated_relays(10, Duration::from_millis(40), &active_workers);
        tokio::task::yield_now().await;

        let staged = Some(StagedStream {
            stream_key: "live-key".to_owned(),
            preview: PreviewHealth::Running {
                process: spawn_dummy_preview_process(),
                playlist_ready: true,
                consecutive_failures: 0,
            },
            publish: PublishState::Live { relays },
        });

        let (handle, actor_task) = spawn_test_actor(&dir.0, staged).await;

        let started = tokio::time::Instant::now();
        handle
            .stop_publishing()
            .await
            .expect("stop_publishing should succeed");
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_millis(250),
            "expected concurrent stop_publishing (~40ms), took {elapsed:?}"
        );
        assert_eq!(active_workers.load(Ordering::SeqCst), 0);
        assert_eq!(handle.status().state, StreamState::PreviewReady);

        drop(handle);
        actor_task.await.expect("actor exited cleanly");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn end_stream_cancels_all_relays_concurrently() {
        let dir = TestDir::new("disconnect");
        let active_workers = Arc::new(AtomicUsize::new(0));
        let relays = spawn_simulated_relays(10, Duration::from_millis(40), &active_workers);
        tokio::task::yield_now().await;

        let staged = Some(StagedStream {
            stream_key: "disconnect-key".to_owned(),
            preview: PreviewHealth::Running {
                process: spawn_dummy_preview_process(),
                playlist_ready: true,
                consecutive_failures: 0,
            },
            publish: PublishState::Live { relays },
        });

        let (handle, actor_task) = spawn_test_actor(&dir.0, staged).await;
        let mut status_rx = handle.subscribe_status();

        let started = tokio::time::Instant::now();
        handle.end_stream("disconnect-key").await;
        tokio::time::timeout(
            Duration::from_secs(2),
            status_rx.wait_for(|status| status.state == StreamState::Offline),
        )
        .await
        .expect("status transitioned to Offline")
        .expect("status channel stayed open");
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_millis(250),
            "expected concurrent end_stream (~40ms), took {elapsed:?}"
        );
        assert_eq!(active_workers.load(Ordering::SeqCst), 0);

        drop(handle);
        actor_task.await.expect("actor exited cleanly");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn actor_shutdown_cleanup_cancels_all_active_relays_concurrently() {
        let dir = TestDir::new("shutdown");
        let active_workers = Arc::new(AtomicUsize::new(0));
        let relays = spawn_simulated_relays(10, Duration::from_millis(40), &active_workers);
        tokio::task::yield_now().await;

        let staged = Some(StagedStream {
            stream_key: "shutdown-key".to_owned(),
            preview: PreviewHealth::Running {
                process: spawn_dummy_preview_process(),
                playlist_ready: true,
                consecutive_failures: 0,
            },
            publish: PublishState::Live { relays },
        });

        let (handle, actor_task) = spawn_test_actor(&dir.0, staged).await;

        let started = tokio::time::Instant::now();
        drop(handle);
        actor_task.await.expect("actor cleanup exited cleanly");
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_millis(250),
            "expected concurrent shutdown cleanup across all relays (~40ms), took {elapsed:?}"
        );
        assert_eq!(active_workers.load(Ordering::SeqCst), 0);
    }

    #[cfg(unix)]
    fn spawn_immediate_exit_process() -> Result<Child> {
        let mut child = tokio::process::Command::new("true")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("spawn immediate-exit test process")?;
        while child.try_wait()?.is_none() {
            std::thread::yield_now();
        }
        Ok(child)
    }

    async fn build_direct_test_actor(
        dir: &Path,
        preview_spawner: PreviewSpawner,
    ) -> (StreamActor, Arc<Telemetry>, watch::Receiver<StreamStatus>) {
        let db_path = dir.join("direct.sqlite3");
        let database = crate::db::connect(&db_path)
            .await
            .expect("connect direct test sqlite db");
        crate::db::run_migrations(&database)
            .await
            .expect("run direct test db migrations");

        let metrics = Arc::new(Metrics::default());
        let telemetry = Arc::new(Telemetry::with_installation_id("direct-test".to_owned()));
        let (_, config_rx) = watch::channel(Arc::new(AppConfig::default()));
        let (status_tx, status_rx) = watch::channel(StreamStatus {
            state: StreamState::Offline,
        });
        let chat = ChatHandle::spawn_with_database(
            database.clone(),
            1,
            15,
            reqwest::Client::new(),
            Arc::clone(&metrics),
            status_rx.clone(),
            config_rx.clone(),
        )
        .await
        .expect("spawn direct test chat handle");

        let preview_dir = dir.join("preview");
        let actor = StreamActor::new_for_preview_bench(
            preview_dir,
            database,
            metrics,
            Arc::clone(&telemetry),
            chat,
            config_rx,
            status_tx,
            preview_spawner,
        )
        .await
        .expect("construct direct test actor");
        (actor, telemetry, status_rx)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn preview_early_exit_churn_stops_after_retry_budget() {
        let dir = TestDir::new("preview-churn");
        let spawn_attempts = Arc::new(AtomicUsize::new(0));
        let spawner_attempts = Arc::clone(&spawn_attempts);
        let spawner: PreviewSpawner = Arc::new(move |_port, _key, preview_dir| {
            spawner_attempts.fetch_add(1, Ordering::SeqCst);
            // Leave a stale segment file to verify cleanup runs during retries and stops after exhaustion.
            let _ = std::fs::write(preview_dir.join("segment_000001.ts"), b"stale");
            spawn_immediate_exit_process()
        });

        let (mut actor, telemetry, status_rx) = build_direct_test_actor(&dir.0, spawner).await;
        actor
            .handle_stage_stream("churn-key".to_owned())
            .await
            .expect("initial stage succeeds");
        assert_eq!(spawn_attempts.load(Ordering::SeqCst), 1);

        for _ in 0..120 {
            actor.check_preview_process_health().await;
        }

        let expected_budget = usize::from(MAX_CONSECUTIVE_PREVIEW_RESTART_FAILURES);
        // 1 initial spawn + 5 restart attempts.
        assert_eq!(spawn_attempts.load(Ordering::SeqCst), 1 + expected_budget);
        // 5 restart failures + 1 terminal exit detection.
        assert_eq!(telemetry.preview_failures(), (1 + expected_budget) as u64);
        assert_eq!(status_rx.borrow().state, StreamState::PreviewFailed);
        assert_eq!(
            actor.preview_health_check_interval(),
            Duration::from_secs(5)
        );
        assert!(!actor.preview_dir.join("segment_000001.ts").exists());

        // Plant a sentinel preview file after exhaustion: subsequent ticks must not run cleanup,
        // spawn replacements, or record additional failures.
        std::fs::write(actor.preview_dir.join("segment_000002.ts"), b"sentinel")
            .expect("write sentinel file");
        for _ in 0..50 {
            actor.check_preview_process_health().await;
        }
        assert_eq!(spawn_attempts.load(Ordering::SeqCst), 1 + expected_budget);
        assert_eq!(telemetry.preview_failures(), (1 + expected_budget) as u64);
        assert!(actor.preview_dir.join("segment_000002.ts").exists());
        assert_eq!(status_rx.borrow().state, StreamState::PreviewFailed);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn preview_spawn_errors_stop_after_retry_budget() {
        let dir = TestDir::new("preview-spawn-err");
        let spawn_attempts = Arc::new(AtomicUsize::new(0));
        let spawner_attempts = Arc::clone(&spawn_attempts);
        let spawner: PreviewSpawner = Arc::new(move |_port, _key, _preview_dir| {
            let attempt = spawner_attempts.fetch_add(1, Ordering::SeqCst);
            if attempt == 0 {
                spawn_immediate_exit_process()
            } else {
                bail!("simulated ffmpeg spawn failure")
            }
        });

        let (mut actor, telemetry, status_rx) = build_direct_test_actor(&dir.0, spawner).await;
        actor
            .handle_stage_stream("spawn-err-key".to_owned())
            .await
            .expect("initial stage succeeds");

        for _ in 0..120 {
            actor.check_preview_process_health().await;
        }

        let expected_budget = usize::from(MAX_CONSECUTIVE_PREVIEW_RESTART_FAILURES);
        assert_eq!(spawn_attempts.load(Ordering::SeqCst), 1 + expected_budget);
        assert_eq!(telemetry.preview_failures(), expected_budget as u64);
        assert_eq!(status_rx.borrow().state, StreamState::PreviewFailed);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn preview_observable_recovery_resets_failure_count_for_later_transient_failures() {
        let dir = TestDir::new("preview-recovery-reset");
        let spawn_attempts = Arc::new(AtomicUsize::new(0));
        let spawner_attempts = Arc::clone(&spawn_attempts);
        let spawner: PreviewSpawner = Arc::new(move |_port, _key, preview_dir| {
            let attempt = spawner_attempts.fetch_add(1, Ordering::SeqCst);
            // Attempts 0..4 exit immediately (4 consecutive restart failures),
            // attempt 4 stays alive and writes a playlist (observable recovery),
            // attempts 5..8 exit immediately again, and attempt 9 recovers again.
            if attempt == 4 || attempt == 9 {
                std::fs::write(preview_dir.join("index.m3u8"), "#EXTM3U\n")
                    .context("write playlist")?;
                Ok(spawn_dummy_preview_process())
            } else {
                spawn_immediate_exit_process()
            }
        });

        let (mut actor, _telemetry, status_rx) = build_direct_test_actor(&dir.0, spawner).await;
        actor
            .handle_stage_stream("recover-key".to_owned())
            .await
            .expect("initial stage succeeds");

        // 4 early exits -> 4 restarts -> attempt 4 spawns a healthy process.
        for _ in 0..4 {
            actor.check_preview_process_health().await;
        }
        assert_eq!(spawn_attempts.load(Ordering::SeqCst), 5);
        assert!(matches!(
            actor.staged.as_ref().expect("staged").preview,
            PreviewHealth::Running {
                consecutive_failures: 4,
                ..
            }
        ));

        // Next health tick observes the live process and index.m3u8 -> resets failure count.
        actor.check_preview_process_health().await;
        assert_eq!(status_rx.borrow().state, StreamState::PreviewReady);
        assert!(matches!(
            actor.staged.as_ref().expect("staged").preview,
            PreviewHealth::Running {
                playlist_ready: true,
                consecutive_failures: 0,
                ..
            }
        ));

        // Simulate a later transient failure followed by 4 more early exits before recovering.
        // Without the reset on observable recovery, this would have exhausted the retry budget.
        actor.kill_staged_preview_for_bench().await;
        for _ in 0..5 {
            actor.check_preview_process_health().await;
        }
        // Next tick observes the newly recovered process and playlist.
        actor.check_preview_process_health().await;

        assert_eq!(spawn_attempts.load(Ordering::SeqCst), 10);
        assert_eq!(status_rx.borrow().state, StreamState::PreviewReady);
        assert!(matches!(
            actor.staged.as_ref().expect("staged").preview,
            PreviewHealth::Running {
                playlist_ready: true,
                consecutive_failures: 0,
                ..
            }
        ));

        actor.handle_end_stream("recover-key").await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn new_staging_session_recovers_after_terminal_preview_failure() {
        let dir = TestDir::new("preview-restage");
        let allow_healthy = Arc::new(AtomicBool::new(false));
        let spawner_healthy = Arc::clone(&allow_healthy);
        let spawner: PreviewSpawner = Arc::new(move |_port, _key, preview_dir| {
            if spawner_healthy.load(Ordering::SeqCst) {
                std::fs::write(preview_dir.join("index.m3u8"), "#EXTM3U\n")
                    .context("write playlist")?;
                Ok(spawn_dummy_preview_process())
            } else {
                spawn_immediate_exit_process()
            }
        });

        let (mut actor, _telemetry, status_rx) = build_direct_test_actor(&dir.0, spawner).await;
        actor
            .handle_stage_stream("session-1".to_owned())
            .await
            .expect("stage session 1");
        for _ in 0..10 {
            actor.check_preview_process_health().await;
        }
        assert_eq!(status_rx.borrow().state, StreamState::PreviewFailed);

        // End failed session and start a new staging session.
        actor.handle_end_stream("session-1").await;
        assert_eq!(status_rx.borrow().state, StreamState::Offline);

        allow_healthy.store(true, Ordering::SeqCst);
        actor
            .handle_stage_stream("session-2".to_owned())
            .await
            .expect("stage session 2");
        actor.check_preview_process_health().await;

        assert_eq!(status_rx.borrow().state, StreamState::PreviewReady);
        let staged = actor.staged.as_ref().expect("session 2 staged");
        assert!(matches!(
            staged.preview,
            PreviewHealth::Running {
                playlist_ready: true,
                consecutive_failures: 0,
                ..
            }
        ));

        actor.handle_end_stream("session-2").await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn healthy_stream_status_transitions_are_preserved() {
        let dir = TestDir::new("preview-healthy-transitions");
        let spawner: PreviewSpawner =
            Arc::new(|_port, _key, _preview_dir| Ok(spawn_dummy_preview_process()));

        let (mut actor, _telemetry, status_rx) = build_direct_test_actor(&dir.0, spawner).await;
        assert_eq!(status_rx.borrow().state, StreamState::Offline);

        actor
            .handle_stage_stream("healthy-key".to_owned())
            .await
            .expect("stage healthy stream");
        assert_eq!(status_rx.borrow().state, StreamState::Preparing);

        // Still preparing while running without a playlist.
        actor.check_preview_process_health().await;
        assert_eq!(status_rx.borrow().state, StreamState::Preparing);

        // Playlist appears -> PreviewReady.
        std::fs::write(actor.preview_dir.join("index.m3u8"), "#EXTM3U\n").expect("write playlist");
        actor.check_preview_process_health().await;
        assert_eq!(status_rx.borrow().state, StreamState::PreviewReady);

        // Publish -> Live.
        actor
            .handle_publish_staged()
            .await
            .expect("publish staged stream");
        assert_eq!(status_rx.borrow().state, StreamState::Live);

        // Stop publishing -> PreviewReady.
        actor
            .handle_stop_publishing()
            .await
            .expect("stop publishing");
        assert_eq!(status_rx.borrow().state, StreamState::PreviewReady);

        // End stream -> Offline.
        actor.handle_end_stream("healthy-key").await;
        assert_eq!(status_rx.borrow().state, StreamState::Offline);
    }
}
