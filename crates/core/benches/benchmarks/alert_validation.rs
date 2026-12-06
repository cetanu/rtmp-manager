use criterion::{BenchmarkId, Criterion};
use rtmp_core::chat::automations::alerts::{Alert, AlertQueue, validate_media};
use rtmp_core::db;
use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const LIBRARY_SIZES: &[usize] = &[10, 10_000];
const TARGET_MEDIA_NAME: &str = "media-0.png";
const REPEATED_BATCH_SIZE: usize = 4;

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

async fn seed_media_library(db_path: &Path, library_size: usize) -> toasty::Db {
    let mut database = db::connect(db_path).await.expect("connect to benchmark db");
    db::run_migrations(&database)
        .await
        .expect("run migrations for benchmark db");

    let mut tx = database.transaction().await.expect("begin seed tx");
    const CHUNK: usize = 500;
    let mut start = 0usize;
    while start < library_size {
        let end = (start + CHUNK).min(library_size);
        let mut sql = String::from(
            "INSERT INTO automation_media (name, content_type, data, allow_repeats) VALUES ",
        );
        for index in start..end {
            if index > start {
                sql.push(',');
            }
            let allow_repeats = if index == 0 { 0 } else { 1 };
            sql.push_str(&format!(
                "('media-{index}.png','image/png','', {allow_repeats})"
            ));
        }
        toasty::sql::statement(&sql)
            .exec(&mut tx)
            .await
            .expect("insert seed media chunk");
        start = end;
    }
    tx.commit().await.expect("commit seed tx");
    database
}

fn text_only_batch() -> Vec<Alert> {
    (0..REPEATED_BATCH_SIZE)
        .map(|index| Alert {
            text: format!("text-only-{index}"),
            image: String::new(),
            video: String::new(),
            sound: String::new(),
            position: None,
            duration_ms: 60_000,
        })
        .collect()
}

fn repeated_media_batch() -> Vec<Alert> {
    (0..REPEATED_BATCH_SIZE)
        .map(|index| Alert {
            text: format!("media-{index}"),
            image: TARGET_MEDIA_NAME.to_owned(),
            video: String::new(),
            sound: String::new(),
            position: None,
            duration_ms: 60_000,
        })
        .collect()
}

pub fn register(criterion: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");

    let temp_dir = TempDir::new("alert-validation");
    let mut group = criterion.benchmark_group("bench_alert_metadata_lookup");
    group.sample_size(20);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(3));

    let scenarios: &[(&str, Vec<Alert>)] = &[
        ("empty", Vec::new()),
        ("text_only", text_only_batch()),
        ("repeated_media", repeated_media_batch()),
    ];

    for &library_size in LIBRARY_SIZES {
        let db_path = temp_dir
            .path()
            .join(format!("media-library-{library_size}.sqlite3"));
        let database = runtime.block_on(seed_media_library(&db_path, library_size));

        for (alert_kind, batch) in scenarios {
            let queue = AlertQueue::new(database.clone());
            let _listener = queue.subscribe();

            group.bench_with_input(
                BenchmarkId::new(*alert_kind, library_size),
                &library_size,
                |bencher, _| {
                    bencher.iter(|| {
                        runtime.block_on(async {
                            validate_media(&database, black_box(batch))
                                .await
                                .expect("validate alert media");
                            let delivered = queue
                                .enqueue(black_box(batch.clone()))
                                .await
                                .expect("enqueue alerts");
                            black_box(delivered);
                        });
                    });
                },
            );
        }
    }

    group.finish();
}
