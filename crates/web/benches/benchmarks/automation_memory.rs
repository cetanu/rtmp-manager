use criterion::{BenchmarkId, Criterion, Throughput};
use rtmp_core::chat::automations::{self, AutomationDefinition, AutomationTrigger, InternalEvent};
use rtmp_core::chat::{EnqueueOutcome, IncomingChatMessage, Source};
use rtmp_core::config::ConfigHandle;
use rtmp_core::db;
use rtmp_core::metrics::Metrics;
use rtmp_core::server::state::AppHandle;
use rtmp_web::web::components::event_memory::memory_inspector_view;
use serde_json::json;
use std::future::poll_fn;
use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use topcoat::context::Cx;
use topcoat::view::View;

const SCOPE_COUNTS: &[usize] = &[100, 10_000];
const OPEN_STATES: &[bool] = &[false, true];
const UNRELATED_REVISIONS: usize = 100;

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

async fn seed_automation_memory(db_path: &Path, scope_count: usize) {
    let (config_handle, _config) = ConfigHandle::open(db_path)
        .await
        .expect("open config db to initialize schema");
    automations::save(
        config_handle.database(),
        None,
        AutomationDefinition {
            name: "Viewer Points".to_owned(),
            trigger: AutomationTrigger::Internal,
            pattern: "type == 'bench.mutate'".to_owned(),
            script: "state.marker = event.marker;".to_owned(),
            enabled: true,
            consume: false,
        },
    )
    .await
    .expect("save benchmark automation");
    let snapshot = automations::snapshot(config_handle.database())
        .await
        .expect("load saved automation");
    let automation_id = snapshot
        .automations
        .first()
        .expect("saved automation exists")
        .id;
    drop(config_handle);

    let mut database = db::connect(db_path).await.expect("connect to seeded db");
    let mut tx = database.transaction().await.expect("begin seed tx");
    const CHUNK: usize = 500;
    let mut start = 0usize;
    while start < scope_count {
        let end = (start + CHUNK).min(scope_count);
        let mut sql =
            String::from("INSERT INTO chat_automation_data (automation_id, scope, data) VALUES ");
        for idx in start..end {
            if idx > start {
                sql.push(',');
            }
            sql.push_str(&format!(
                "({automation_id},'twitch:viewer-{idx:05}','{{\"points\":{idx},\"streak\":{},\"badge\":\"regular\"}}')",
                idx % 10
            ));
        }
        toasty::sql::statement(&sql)
            .exec(&mut tx)
            .await
            .expect("insert seed chat_automation_data chunk");
        start = end;
    }
    tx.commit().await.expect("commit seed tx");
}

fn unrelated_chat_message(sequence: u64) -> IncomingChatMessage {
    IncomingChatMessage {
        source: Source::Twitch,
        external_id: format!("bench-unrelated-{sequence}"),
        author: format!("Viewer{sequence}"),
        user_id: Some(format!("viewer-{sequence}")),
        text: format!("Ordinary chat message #{sequence}"),
        parts: Vec::new(),
        avatar_url: None,
        sent_at: None,
    }
}

async fn drain_triggered_swap<V: View>(mut view: Pin<&mut V>, app: &AppHandle, cx: &Cx) -> usize {
    let queries_before = app.chat.automation_memory_queries();
    let noop_waker = Waker::noop();
    let mut noop_cx = Context::from_waker(noop_waker);
    match view.as_mut().poll_swap(&mut noop_cx) {
        Poll::Ready(Ok(Some(swap))) => swap.replacement.render(cx).len(),
        Poll::Ready(Ok(None)) => 0,
        Poll::Ready(Err(error)) => panic!("memory inspector swap failed: {error:#}"),
        Poll::Pending => {
            if app.chat.automation_memory_queries() > queries_before {
                match poll_fn(|wcx| view.as_mut().poll_swap(wcx))
                    .await
                    .expect("memory inspector swap completes")
                {
                    Some(swap) => swap.replacement.render(cx).len(),
                    None => 0,
                }
            } else {
                0
            }
        }
    }
}

pub fn register(criterion: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");

    let temp_dir = TempDir::new("automation-memory");
    let mut group = criterion.benchmark_group("bench_memory_inspector_refresh");
    group.sample_size(10);
    group.warm_up_time(Duration::from_millis(300));
    group.measurement_time(Duration::from_secs(2));
    group.throughput(Throughput::Elements(UNRELATED_REVISIONS as u64));

    let http_client = reqwest::Client::new();

    for &scope_count in SCOPE_COUNTS {
        let template_path = temp_dir
            .path()
            .join(format!("template-scopes-{scope_count}.sqlite3"));
        runtime.block_on(seed_automation_memory(&template_path, scope_count));

        for &open in OPEN_STATES {
            let state_label = if open { "open" } else { "closed" };
            let sample_path = temp_dir
                .path()
                .join(format!("run-{scope_count}-{state_label}.sqlite3"));
            std::fs::copy(&template_path, &sample_path).expect("copy template sqlite db");

            let app_handle = runtime.block_on(async {
                let (config_handle, _config) = ConfigHandle::open(&sample_path)
                    .await
                    .expect("open benchmark config db");
                let metrics = Arc::new(Metrics::default());
                AppHandle::new(metrics, config_handle, http_client.clone(), 1935)
                    .await
                    .expect("create benchmark app handle")
            });

            let message_seq = AtomicU64::new(1);

            group.bench_with_input(
                BenchmarkId::new(format!("scopes_{scope_count}"), state_label),
                &(scope_count, open),
                |bencher, &(_scope_count, open)| {
                    bencher.iter_custom(|iters| {
                        let mut total = Duration::ZERO;
                        for _ in 0..iters {
                            let started = Instant::now();
                            let (queries, rendered_bytes) = runtime.block_on(async {
                                let cx = Cx::new().with(app_handle.clone());
                                let queries_start = app_handle.chat.automation_memory_queries();
                                let mut view = pin!(
                                    memory_inspector_view(&cx, open, true)
                                        .expect("build memory inspector view")
                                );
                                let first = poll_fn(|wcx| view.as_mut().poll_first(wcx))
                                    .await
                                    .expect("render initial memory inspector view");
                                let mut rendered_bytes = first.content.render(&cx).len();

                                for _ in 0..UNRELATED_REVISIONS {
                                    let seq = message_seq.fetch_add(1, Ordering::Relaxed);
                                    let outcome = app_handle
                                        .chat
                                        .enqueue(unrelated_chat_message(seq))
                                        .await
                                        .expect("enqueue unrelated chat message");
                                    assert_eq!(outcome, EnqueueOutcome::Accepted);
                                    if first.live {
                                        rendered_bytes +=
                                            drain_triggered_swap(view.as_mut(), &app_handle, &cx)
                                                .await;
                                    }
                                }

                                let queries =
                                    app_handle.chat.automation_memory_queries() - queries_start;
                                (queries, rendered_bytes)
                            });
                            total += started.elapsed();
                            black_box((queries, rendered_bytes));
                        }
                        total
                    });
                },
            );

            // Verify mutation visibility for both open and reopened inspectors.
            runtime.block_on(async {
                let cx = Cx::new().with(app_handle.clone());
                let marker = format!("updated-{scope_count}-{state_label}");
                let event = InternalEvent::new(
                    "bench.mutate",
                    format!("bench-mutate-{scope_count}-{state_label}"),
                    json!({ "marker": marker }),
                );
                if open {
                    let mut view = pin!(
                        memory_inspector_view(&cx, true, true)
                            .expect("build open memory inspector view")
                    );
                    let first = poll_fn(|wcx| view.as_mut().poll_first(wcx))
                        .await
                        .expect("render open memory inspector view");
                    assert!(first.live);
                    let initial_html = first.content.render(&cx);
                    assert!(!initial_html.contains(&marker));

                    let executed = app_handle
                        .chat
                        .process_internal_event(event)
                        .await
                        .expect("process mutating internal event");
                    assert!(executed);

                    let swap = poll_fn(|wcx| view.as_mut().poll_swap(wcx))
                        .await
                        .expect("poll open memory inspector swap")
                        .expect("open inspector receives swap after memory mutation");
                    let updated_html = swap.replacement.render(&cx);
                    assert!(updated_html.contains(&marker));
                } else {
                    let executed = app_handle
                        .chat
                        .process_internal_event(event)
                        .await
                        .expect("process mutating internal event while closed");
                    assert!(executed);

                    let mut reopened = pin!(
                        memory_inspector_view(&cx, true, true)
                            .expect("reopen memory inspector view")
                    );
                    let first = poll_fn(|wcx| reopened.as_mut().poll_first(wcx))
                        .await
                        .expect("render reopened memory inspector view");
                    let reopened_html = first.content.render(&cx);
                    assert!(reopened_html.contains(&marker));
                }
            });

            drop(app_handle);
            let _ = std::fs::remove_file(&sample_path);
            let _ = std::fs::remove_file(format!("{}-wal", sample_path.display()));
            let _ = std::fs::remove_file(format!("{}-shm", sample_path.display()));
        }
    }

    group.finish();
}
