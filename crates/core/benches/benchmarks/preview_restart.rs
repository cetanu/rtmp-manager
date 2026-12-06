use anyhow::{Context, Result};
use criterion::{BatchSize, BenchmarkId, Criterion};
use rtmp_core::chat::ChatHandle;
use rtmp_core::config::AppConfig;
use rtmp_core::db;
use rtmp_core::metrics::Metrics;
use rtmp_core::server::preview::{StreamState, StreamStatus};
use rtmp_core::server::stream_actor::{PreviewSpawner, StreamActor};
use rtmp_core::telemetry::Telemetry;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::process::Child;
use tokio::sync::watch;

const HEALTH_CHECK_TICKS: usize = 120;

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before UNIX_EPOCH")
            .as_nanos();
        let sequence = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rtmp-core-bench-{prefix}-{}-{unique}-{sequence}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create benchmark temp directory");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct DirCleanupGuard(PathBuf);

impl Drop for DirCleanupGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn spawn_immediate_exit_child(_port: u16, _stream_key: &str, _preview_dir: &Path) -> Result<Child> {
    #[cfg(unix)]
    let mut child = tokio::process::Command::new("true")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn immediate-exit preview fixture")?;
    #[cfg(windows)]
    let mut child = tokio::process::Command::new("cmd")
        .args(["/C", "exit", "0"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn immediate-exit preview fixture")?;

    // Ensure the child has already exited before the next synchronous health-check tick,
    // matching an FFmpeg process that exits within the 500ms production polling interval.
    while child.try_wait()?.is_none() {
        std::thread::yield_now();
    }
    Ok(child)
}

fn spawn_healthy_playlist_child(
    _port: u16,
    _stream_key: &str,
    preview_dir: &Path,
) -> Result<Child> {
    std::fs::write(
        preview_dir.join("index.m3u8"),
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n",
    )
    .context("write fixture preview playlist")?;
    #[cfg(unix)]
    let child = tokio::process::Command::new("sleep")
        .arg("60")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn healthy preview fixture")?;
    #[cfg(windows)]
    let child = tokio::process::Command::new("cmd")
        .args(["/C", "ping", "-n", "60", "127.0.0.1"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn healthy preview fixture")?;
    Ok(child)
}

pub fn register(criterion: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");

    let temp_dir = TempDir::new("preview-restart");
    let db_path = temp_dir.path().join("bench.sqlite3");
    let (database, metrics, config_rx, chat) = runtime.block_on(async {
        let database = db::connect(&db_path)
            .await
            .expect("connect benchmark sqlite db");
        db::run_migrations(&database)
            .await
            .expect("run benchmark db migrations");
        let metrics = Arc::new(Metrics::default());
        let (_, config_rx) = watch::channel(Arc::new(AppConfig::default()));
        let (_, status_rx) = watch::channel(StreamStatus {
            state: StreamState::Offline,
        });
        let chat = ChatHandle::spawn_with_database(
            database.clone(),
            1,
            15,
            reqwest::Client::new(),
            Arc::clone(&metrics),
            status_rx,
            config_rx.clone(),
        )
        .await
        .expect("spawn benchmark chat handle");
        (database, metrics, config_rx, chat)
    });

    let mut group = criterion.benchmark_group("bench_preview_restart_churn");
    group.sample_size(10);
    group.warm_up_time(Duration::from_millis(500));
    group.measurement_time(Duration::from_secs(2));

    let immediate_exit_spawner: PreviewSpawner = Arc::new(spawn_immediate_exit_child);
    let iter_counter = AtomicU64::new(0);
    group.bench_with_input(
        BenchmarkId::new("immediate_exit", HEALTH_CHECK_TICKS),
        &HEALTH_CHECK_TICKS,
        |bencher, &ticks| {
            bencher.iter_batched(
                || {
                    let id = iter_counter.fetch_add(1, Ordering::Relaxed);
                    let preview_dir = temp_dir.path().join(format!("immediate-exit-{id}"));
                    let telemetry = Arc::new(Telemetry::with_installation_id(
                        "bench-preview-restart".to_owned(),
                    ));
                    let (status_tx, _status_rx) = watch::channel(StreamStatus {
                        state: StreamState::Offline,
                    });
                    let mut actor = runtime
                        .block_on(StreamActor::new_for_preview_bench(
                            preview_dir.clone(),
                            database.clone(),
                            Arc::clone(&metrics),
                            telemetry,
                            chat.clone(),
                            config_rx.clone(),
                            status_tx,
                            Arc::clone(&immediate_exit_spawner),
                        ))
                        .expect("create benchmark stream actor");
                    runtime
                        .block_on(actor.stage_for_preview_bench("bench-stream".to_owned()))
                        .expect("stage benchmark stream");
                    (actor, DirCleanupGuard(preview_dir))
                },
                |(mut actor, guard)| {
                    runtime.block_on(async {
                        for _ in 0..ticks {
                            actor.tick_preview_health().await;
                        }
                    });
                    (actor, guard)
                },
                BatchSize::PerIteration,
            );
        },
    );

    let healthy_spawner: PreviewSpawner = Arc::new(spawn_healthy_playlist_child);
    let healthy_counter = AtomicU64::new(0);
    group.bench_with_input(
        BenchmarkId::new("recovered_then_transient_failure", HEALTH_CHECK_TICKS),
        &HEALTH_CHECK_TICKS,
        |bencher, &ticks| {
            let half_ticks = ticks / 2;
            bencher.iter_batched(
                || {
                    let id = healthy_counter.fetch_add(1, Ordering::Relaxed);
                    let preview_dir = temp_dir.path().join(format!("healthy-{id}"));
                    let telemetry = Arc::new(Telemetry::with_installation_id(
                        "bench-preview-healthy".to_owned(),
                    ));
                    let (status_tx, _status_rx) = watch::channel(StreamStatus {
                        state: StreamState::Offline,
                    });
                    let mut actor = runtime
                        .block_on(StreamActor::new_for_preview_bench(
                            preview_dir.clone(),
                            database.clone(),
                            Arc::clone(&metrics),
                            telemetry,
                            chat.clone(),
                            config_rx.clone(),
                            status_tx,
                            Arc::clone(&healthy_spawner),
                        ))
                        .expect("create benchmark stream actor");
                    runtime
                        .block_on(actor.stage_for_preview_bench("bench-stream".to_owned()))
                        .expect("stage benchmark stream");
                    (actor, DirCleanupGuard(preview_dir))
                },
                |(mut actor, guard)| {
                    runtime.block_on(async {
                        for _ in 0..half_ticks {
                            actor.tick_preview_health().await;
                        }
                        actor.kill_staged_preview_for_bench().await;
                        for _ in half_ticks..ticks {
                            actor.tick_preview_health().await;
                        }
                    });
                    (actor, guard)
                },
                BatchSize::PerIteration,
            );
        },
    );

    group.finish();
}
