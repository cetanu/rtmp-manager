use criterion::{Criterion, SamplingMode};
use rtmp_core::backup::verify_passphrase;
use rtmp_core::config::{ConfigForm, ConfigHandle, ConfigStore, ServerForm, WebAuthForm};
use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;

const TICK_INTERVAL: Duration = Duration::from_millis(1);
const PASSPHRASE_A: &str = "benchmark-backup-passphrase-alpha";
const PASSPHRASE_B: &str = "benchmark-backup-passphrase-bravo";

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

fn rotate_passphrase_form(current: &str, next: &str) -> ConfigForm {
    ConfigForm {
        web_auth: Some(WebAuthForm {
            current_backup_passphrase: Some(current.to_owned()),
            backup_passphrase: Some(next.to_owned()),
            ..WebAuthForm::default()
        }),
        ..ConfigForm::default()
    }
}

fn ordinary_save_form(duration_secs: u64) -> ConfigForm {
    ConfigForm {
        server: Some(ServerForm {
            test_stream_duration_secs: Some(duration_secs),
            ..ServerForm::default()
        }),
        ..ConfigForm::default()
    }
}

async fn run_with_tick_monitor<F, Fut>(operation: F) -> Duration
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let (stop_tx, mut stop_rx) = watch::channel(false);
    let monitor = tokio::spawn(async move {
        let mut max_delay = Duration::ZERO;
        loop {
            let started = Instant::now();
            tokio::select! {
                _ = stop_rx.changed() => {
                    let delay = started.elapsed().saturating_sub(TICK_INTERVAL);
                    max_delay = max_delay.max(delay);
                    if *stop_rx.borrow() {
                        break;
                    }
                }
                _ = tokio::time::sleep(TICK_INTERVAL) => {
                    let delay = started.elapsed().saturating_sub(TICK_INTERVAL);
                    max_delay = max_delay.max(delay);
                }
            }
        }
        max_delay
    });

    // Ensure the timer task is registered before running the operation.
    tokio::task::yield_now().await;
    operation().await;
    let _ = stop_tx.send(true);
    monitor.await.expect("tick monitor task completed")
}

async fn setup_handle(db_path: &Path) -> ConfigHandle {
    let (handle, _) = ConfigHandle::open(db_path)
        .await
        .expect("open benchmark config handle");
    let seed_form = ConfigForm {
        web_auth: Some(WebAuthForm {
            backup_passphrase: Some(PASSPHRASE_A.to_owned()),
            ..WebAuthForm::default()
        }),
        ..ConfigForm::default()
    };
    handle
        .save_form(seed_form)
        .await
        .expect("seed initial backup passphrase");
    handle
}

pub fn register(criterion: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build single-worker tokio runtime");

    let temp_dir = TempDir::new("settings-kdf");
    let db_path = temp_dir.path().join("config.sqlite3");
    let handle = runtime.block_on(setup_handle(&db_path));

    let mut current_is_a = true;
    let mut duration_toggle = false;

    let mut delay_group = criterion.benchmark_group("bench_save_passphrase_scheduler_delay");
    delay_group.sampling_mode(SamplingMode::Flat);
    delay_group.sample_size(10);
    // Use minimal warmup/measurement budgets so `iter_custom` executes 1 iteration per sample
    // even when scheduler delay drops to sub-millisecond durations.
    delay_group.warm_up_time(Duration::from_nanos(1));
    delay_group.measurement_time(Duration::from_nanos(1));

    delay_group.bench_function("rotate_passphrase_max_tick_delay", |bencher| {
        bencher.iter_custom(|iters| {
            runtime.block_on(async {
                let mut total_max_delay = Duration::ZERO;
                for _ in 0..iters {
                    let (current, next) = if current_is_a {
                        (PASSPHRASE_A, PASSPHRASE_B)
                    } else {
                        (PASSPHRASE_B, PASSPHRASE_A)
                    };
                    let form = rotate_passphrase_form(current, next);
                    let max_delay = run_with_tick_monitor(|| async {
                        let (updated, changed, _) = handle
                            .save_form(black_box(form))
                            .await
                            .expect("rotate backup passphrase");
                        assert!(changed);
                        black_box(updated);
                    })
                    .await;
                    current_is_a = !current_is_a;
                    total_max_delay += max_delay;
                }
                total_max_delay.max(Duration::from_nanos(1))
            })
        });
    });

    delay_group.bench_function("ordinary_save_max_tick_delay", |bencher| {
        bencher.iter_custom(|iters| {
            runtime.block_on(async {
                let mut total_max_delay = Duration::ZERO;
                for _ in 0..iters {
                    duration_toggle = !duration_toggle;
                    let form = ordinary_save_form(if duration_toggle { 20 } else { 25 });
                    let max_delay = run_with_tick_monitor(|| async {
                        let (updated, changed, _) = handle
                            .save_form(black_box(form))
                            .await
                            .expect("ordinary settings save");
                        assert!(changed);
                        black_box(updated);
                    })
                    .await;
                    total_max_delay += max_delay;
                }
                total_max_delay.max(Duration::from_nanos(1))
            })
        });
    });

    delay_group.bench_function("rotate_passphrase_save", |bencher| {
        bencher.iter_custom(|iters| {
            runtime.block_on(async {
                let started = Instant::now();
                for _ in 0..iters {
                    let (current, next) = if current_is_a {
                        (PASSPHRASE_A, PASSPHRASE_B)
                    } else {
                        (PASSPHRASE_B, PASSPHRASE_A)
                    };
                    let form = rotate_passphrase_form(current, next);
                    let (updated, changed, _) = handle
                        .save_form(black_box(form))
                        .await
                        .expect("rotate backup passphrase");
                    assert!(changed);
                    black_box(updated);
                    current_is_a = !current_is_a;
                }
                started.elapsed()
            })
        });
    });

    delay_group.bench_function("ordinary_save", |bencher| {
        bencher.iter_custom(|iters| {
            runtime.block_on(async {
                let started = Instant::now();
                for _ in 0..iters {
                    duration_toggle = !duration_toggle;
                    let form = ordinary_save_form(if duration_toggle { 30 } else { 35 });
                    let (updated, changed, _) = handle
                        .save_form(black_box(form))
                        .await
                        .expect("ordinary settings save");
                    assert!(changed);
                    black_box(updated);
                }
                started.elapsed()
            })
        });
    });

    delay_group.finish();

    // Verify the newly persisted credential reloads cleanly from SQLite.
    runtime.block_on(async {
        let (expected_current, expected_previous) = if current_is_a {
            (PASSPHRASE_A, PASSPHRASE_B)
        } else {
            (PASSPHRASE_B, PASSPHRASE_A)
        };
        let (_, reloaded) = ConfigStore::open(&db_path)
            .await
            .expect("reopen persisted config store");
        assert!(
            verify_passphrase(&reloaded.web_auth.backup_passphrase_hash, expected_current),
            "reloaded backup passphrase hash must verify against the latest passphrase"
        );
        assert!(
            !verify_passphrase(&reloaded.web_auth.backup_passphrase_hash, expected_previous),
            "reloaded backup passphrase hash must reject the previous passphrase"
        );
    });
}
