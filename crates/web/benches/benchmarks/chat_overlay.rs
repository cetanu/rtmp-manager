use criterion::{BenchmarkId, Criterion, Throughput};
use futures_util::StreamExt;
use rtmp_core::chat::{ChatHandle, ChatInbox, EnqueueOutcome, IncomingChatMessage, Source};
use rtmp_core::config::ChatSettings;
use rtmp_core::db;
use rtmp_core::metrics::Metrics;
use rtmp_core::server::preview::{StreamState, StreamStatus};
use rtmp_web::web::subscribe_overlay_events;
use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;

const HISTORY_LENS: &[usize] = &[100, 10_000];
const VIEWER_COUNTS: &[usize] = &[1, 8];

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
            "rtmp-web-bench-{prefix}-{}-{unique}-{sequence}",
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

async fn seed_chat_history(db_path: &Path, history_len: usize) {
    let inbox = ChatInbox::open(db_path, history_len.max(50))
        .await
        .expect("open chat inbox to initialize schema");
    drop(inbox);

    let mut database = db::connect(db_path).await.expect("connect to seeded db");
    let mut tx = database.transaction().await.expect("begin seed tx");
    const CHUNK: usize = 500;
    let mut start = 1usize;
    while start <= history_len {
        let end = (start + CHUNK - 1).min(history_len);
        let mut sql = String::from(
            "INSERT INTO chat_messages (source, external_id, author, text, emoji_data, avatar_url, sent_at, received_at_unix_ms) VALUES ",
        );
        for id in start..=end {
            if id > start {
                sql.push(',');
            }
            sql.push_str(&format!(
                "('twitch','seed-{id}','Viewer{id}','Hello chat history message #{id}',NULL,NULL,NULL,{id})"
            ));
        }
        toasty::sql::statement(&sql)
            .exec(&mut tx)
            .await
            .expect("insert seed chat_messages chunk");
        start = end + 1;
    }
    tx.commit().await.expect("commit seed tx");
}

fn non_queue_settings(capacity: usize) -> ChatSettings {
    ChatSettings {
        queue_mode: false,
        queue_capacity: capacity.max(50),
        ..ChatSettings::default()
    }
}

fn synthetic_append(sequence: u64) -> IncomingChatMessage {
    IncomingChatMessage {
        source: Source::Twitch,
        external_id: format!("bench-append-{sequence}"),
        author: format!("BenchViewer{sequence}"),
        user_id: Some(format!("bench-user-{sequence}")),
        text: format!("Incremental overlay update #{sequence}"),
        parts: Vec::new(),
        avatar_url: None,
        sent_at: None,
    }
}

pub fn register(criterion: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");

    let temp_dir = TempDir::new("chat-overlay");
    let mut group = criterion.benchmark_group("bench_overlay_append");
    group.sample_size(10);
    group.warm_up_time(Duration::from_millis(300));
    group.measurement_time(Duration::from_secs(2));
    group.throughput(Throughput::Elements(1));

    let http_client = reqwest::Client::new();
    let (_status_tx, status_rx) = watch::channel(StreamStatus {
        state: StreamState::Offline,
    });

    for &history_len in HISTORY_LENS {
        let template_path = temp_dir
            .path()
            .join(format!("template-history-{history_len}.sqlite3"));
        runtime.block_on(seed_chat_history(&template_path, history_len));

        for &viewers in VIEWER_COUNTS {
            let sample_counter = AtomicU64::new(0);
            group.bench_with_input(
                BenchmarkId::new(
                    format!("history_{history_len}"),
                    format!("viewers_{viewers}"),
                ),
                &(history_len, viewers),
                |bencher, &(history_len, viewers)| {
                    bencher.iter_custom(|iters| {
                        let sample_id = sample_counter.fetch_add(1, Ordering::Relaxed);
                        let sample_path = temp_dir.path().join(format!(
                            "sample-{history_len}-{viewers}-{sample_id}.sqlite3"
                        ));
                        std::fs::copy(&template_path, &sample_path)
                            .expect("copy template sqlite db");

                        let (chat, mut streams) = runtime.block_on(async {
                            let metrics = Arc::new(Metrics::default());
                            let chat = ChatHandle::spawn(
                                &sample_path,
                                history_len.max(50),
                                10,
                                http_client.clone(),
                                metrics,
                                status_rx.clone(),
                            )
                            .await
                            .expect("spawn chat handle");
                            chat.apply_config(non_queue_settings(history_len))
                                .await
                                .expect("disable queue mode");
                            let initial_revision = chat.overlay_revision();
                            let streams = (0..viewers)
                                .map(|_| {
                                    subscribe_overlay_events(chat.clone(), Some(initial_revision))
                                })
                                .collect::<Vec<_>>();
                            (chat, streams)
                        });

                        let mut total = Duration::ZERO;
                        for iter in 0..iters {
                            let message = synthetic_append(sample_id * 1_000_000 + iter);
                            let started = Instant::now();
                            let bytes = runtime.block_on(async {
                                let outcome = chat
                                    .enqueue(message)
                                    .await
                                    .expect("enqueue overlay message");
                                assert_eq!(outcome, EnqueueOutcome::Accepted);
                                let mut bytes = 0usize;
                                for stream in &mut streams {
                                    let event = stream
                                        .next()
                                        .await
                                        .expect("overlay subscriber receives update");
                                    bytes += event.data.len();
                                    black_box(event);
                                }
                                bytes
                            });
                            total += started.elapsed();
                            black_box(bytes);
                        }

                        drop(streams);
                        drop(chat);
                        let _ = std::fs::remove_file(&sample_path);
                        let _ = std::fs::remove_file(format!("{}-wal", sample_path.display()));
                        let _ = std::fs::remove_file(format!("{}-shm", sample_path.display()));
                        total
                    });
                },
            );
        }
    }

    group.finish();
}
