use criterion::{BatchSize, BenchmarkId, Criterion, Throughput};
use rtmp_core::chat::{ChatInbox, EnqueueOutcome, IncomingChatMessage, Source};
use rtmp_core::db;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SEEN_ID_RETENTION_MULTIPLIER: usize = 4;
const CLAIMS_PER_BATCH: usize = 32;
const RETENTION_SIZES: &[usize] = &[400, 40_000];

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

fn synthetic_message(external_id: String) -> IncomingChatMessage {
    IncomingChatMessage {
        source: Source::Twitch,
        external_id,
        author: "bench-user".to_string(),
        user_id: Some("bench-user-id".to_string()),
        text: "hello from benchmark".to_string(),
        parts: Vec::new(),
        avatar_url: None,
        sent_at: None,
    }
}

async fn seed_seen_boundary(db_path: &Path, retention_size: usize) {
    let capacity = retention_size / SEEN_ID_RETENTION_MULTIPLIER;
    // Initialize schema and chat_state row via ChatInbox::open.
    let inbox = ChatInbox::open(db_path, capacity)
        .await
        .expect("open chat inbox to initialize schema");
    drop(inbox);

    let mut database = db::connect(db_path).await.expect("connect to seeded db");
    let mut tx = database.transaction().await.expect("begin seed tx");
    // Batch multi-row inserts so seeding 40,000 rows finishes in milliseconds.
    const CHUNK: usize = 500;
    let mut start = 1usize;
    while start <= retention_size {
        let end = (start + CHUNK - 1).min(retention_size);
        let mut sql = String::from("INSERT INTO chat_seen (source, external_id) VALUES ");
        for id in start..=end {
            if id > start {
                sql.push(',');
            }
            sql.push_str(&format!("('twitch','seed-{id}')"));
        }
        toasty::sql::statement(&sql)
            .exec(&mut tx)
            .await
            .expect("insert seed chat_seen chunk");
        start = end + 1;
    }
    tx.commit().await.expect("commit seed tx");
}

pub fn register(criterion: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");

    let temp_dir = TempDir::new("chat-seen");
    let mut group = criterion.benchmark_group("bench_chat_seen_turnover");
    group.sample_size(20);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(5));
    group.throughput(Throughput::Elements(CLAIMS_PER_BATCH as u64));

    let messages: Vec<IncomingChatMessage> = (0..CLAIMS_PER_BATCH)
        .map(|index| synthetic_message(format!("turnover-{index}")))
        .collect();

    for &retention_size in RETENTION_SIZES {
        let capacity = retention_size / SEEN_ID_RETENTION_MULTIPLIER;
        let template_path = temp_dir
            .path()
            .join(format!("template-boundary-{retention_size}.sqlite3"));
        runtime.block_on(seed_seen_boundary(&template_path, retention_size));

        let iter_counter = AtomicU64::new(0);
        group.bench_with_input(
            BenchmarkId::new("at_boundary", retention_size),
            &retention_size,
            |bencher, _| {
                bencher.iter_batched(
                    || {
                        let id = iter_counter.fetch_add(1, Ordering::Relaxed);
                        let iter_path = temp_dir
                            .path()
                            .join(format!("iter-boundary-{retention_size}-{id}.sqlite3"));
                        std::fs::copy(&template_path, &iter_path).expect("copy template sqlite db");
                        let inbox = runtime
                            .block_on(ChatInbox::open(&iter_path, capacity))
                            .expect("open seeded chat inbox");
                        (inbox, iter_path)
                    },
                    |(mut inbox, iter_path)| {
                        runtime.block_on(async {
                            for message in &messages {
                                let outcome = inbox
                                    .enqueue(message.clone())
                                    .await
                                    .expect("enqueue turnover message");
                                assert_eq!(outcome, EnqueueOutcome::Accepted);
                            }
                        });
                        drop(inbox);
                        let _ = std::fs::remove_file(&iter_path);
                        let _ = std::fs::remove_file(format!("{}-wal", iter_path.display()));
                        let _ = std::fs::remove_file(format!("{}-shm", iter_path.display()));
                    },
                    BatchSize::PerIteration,
                );
            },
        );

        let approach_seed = retention_size.saturating_sub(CLAIMS_PER_BATCH - 1);
        let approach_template = temp_dir
            .path()
            .join(format!("template-approach-{retention_size}.sqlite3"));
        runtime.block_on(seed_seen_boundary(&approach_template, approach_seed));

        let approach_counter = AtomicU64::new(0);
        group.bench_with_input(
            BenchmarkId::new("approach_and_overflow", retention_size),
            &retention_size,
            |bencher, _| {
                bencher.iter_batched(
                    || {
                        let id = approach_counter.fetch_add(1, Ordering::Relaxed);
                        let iter_path = temp_dir
                            .path()
                            .join(format!("iter-approach-{retention_size}-{id}.sqlite3"));
                        std::fs::copy(&approach_template, &iter_path)
                            .expect("copy template sqlite db");
                        let inbox = runtime
                            .block_on(ChatInbox::open(&iter_path, capacity))
                            .expect("open seeded chat inbox");
                        (inbox, iter_path)
                    },
                    |(mut inbox, iter_path)| {
                        runtime.block_on(async {
                            for message in &messages {
                                let outcome = inbox
                                    .enqueue(message.clone())
                                    .await
                                    .expect("enqueue approach message");
                                assert_eq!(outcome, EnqueueOutcome::Accepted);
                            }
                        });
                        drop(inbox);
                        let _ = std::fs::remove_file(&iter_path);
                        let _ = std::fs::remove_file(format!("{}-wal", iter_path.display()));
                        let _ = std::fs::remove_file(format!("{}-shm", iter_path.display()));
                    },
                    BatchSize::PerIteration,
                );
            },
        );
    }

    group.finish();
}
