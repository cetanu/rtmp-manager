use criterion::{BenchmarkId, Criterion, Throughput};
use rtmp_core::config::ConfigHandle;
use rtmp_core::metrics::Metrics;
use rtmp_core::server::state::AppHandle;
use rtmp_core::webhook_audit::{CAPACITY, WebhookAuditRecord, WebhookOutcome};
use rtmp_web::web::components::webhook_audit::{
    formatted_payload_stats, webhook_audit_detail_view, webhook_audit_table_view,
};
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

const BODY_SIZES: &[(&str, usize)] = &[("1KiB", 1024), ("128KiB", 128 * 1024)];
const INSPECTING_STATES: &[(&str, bool)] = &[("closed", false), ("inspecting", true)];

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

fn synthetic_json_body(target_bytes: usize, seq: u64) -> Vec<u8> {
    let mut body = format!(r#"{{"event":"chat.message","seq":{seq},"items":["#);
    let mut idx = 0usize;
    while body.len() + 72 < target_bytes {
        if idx > 0 {
            body.push(',');
        }
        body.push_str(&format!(
            r#"{{"id":{idx},"user":"viewer_{idx}","text":"synthetic payload item"}}"#
        ));
        idx += 1;
    }
    body.push_str("]}");
    body.into_bytes()
}

fn synthetic_headers() -> Vec<(String, String)> {
    vec![
        ("Content-Type".to_owned(), "application/json".to_owned()),
        ("Authorization".to_owned(), "Bearer bench-secret".to_owned()),
        ("X-Webhook-Id".to_owned(), "evt-bench-123".to_owned()),
    ]
}

async fn drain_table_swap<V: View>(mut view: Pin<&mut V>, cx: &Cx) -> String {
    tokio::task::unconstrained(async {
        let noop_waker = Waker::noop();
        let mut noop_cx = Context::from_waker(noop_waker);
        let mut html = String::new();
        loop {
            match view.as_mut().poll_swap(&mut noop_cx) {
                Poll::Ready(Ok(Some(swap))) => {
                    html = swap.replacement.render(cx);
                }
                Poll::Ready(Ok(None)) | Poll::Pending => break,
                Poll::Ready(Err(error)) => panic!("webhook audit table swap failed: {error:#}"),
            }
        }
        html
    })
    .await
}

pub fn register(criterion: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");

    let temp_dir = TempDir::new("webhook-inspector");
    let mut group = criterion.benchmark_group("bench_audit_table_update");
    group.sample_size(10);
    group.warm_up_time(Duration::from_millis(300));
    group.measurement_time(Duration::from_secs(2));
    group.throughput(Throughput::Elements(1));

    let http_client = reqwest::Client::new();
    let headers = synthetic_headers();

    for &(size_label, body_size) in BODY_SIZES {
        let body = synthetic_json_body(body_size, 0);
        assert!(
            serde_json::from_slice::<serde_json::Value>(&body).is_ok(),
            "synthetic fixture must be valid JSON"
        );

        for &(inspect_label, inspecting) in INSPECTING_STATES {
            let db_path = temp_dir
                .path()
                .join(format!("run-{size_label}-{inspect_label}.sqlite3"));

            let app_handle = runtime.block_on(async {
                let (config_handle, _config) = ConfigHandle::open(&db_path)
                    .await
                    .expect("open benchmark config db");
                let metrics = Arc::new(Metrics::default());
                AppHandle::new(metrics, config_handle, http_client.clone(), 1935)
                    .await
                    .expect("create benchmark app handle")
            });

            // Fill all 25 slots with valid synthetic JSON of `body_size`.
            for seq in 0..CAPACITY {
                let seed_body = synthetic_json_body(body_size, seq as u64);
                app_handle.webhook_audit.record(WebhookAuditRecord {
                    method: "POST",
                    platform: "kick",
                    outcome: WebhookOutcome::Accepted,
                    status_code: 200,
                    detail: Some("Accepted"),
                    content_type: Some("application/json"),
                    headers: &headers,
                    body: &seed_body,
                });
            }

            let seq_counter = AtomicU64::new(CAPACITY as u64);

            group.bench_with_input(
                BenchmarkId::new(size_label, inspect_label),
                &(body_size, inspecting),
                |bencher, &(_body_size, inspecting)| {
                    bencher.iter_custom(|iters| {
                        runtime.block_on(async {
                            let cx = Cx::new().with(app_handle.clone());
                            let mut table = pin!(webhook_audit_table_view(&cx, true));
                            let first = poll_fn(|wcx| table.as_mut().poll_first(wcx))
                                .await
                                .expect("render initial webhook audit table");
                            assert!(first.live);
                            black_box(first.content.render(&cx).len());

                            let mut total = Duration::ZERO;
                            for _ in 0..iters {
                                let seq = seq_counter.fetch_add(1, Ordering::Relaxed);
                                let detail = format!("Accepted #{seq}");
                                let started = Instant::now();
                                app_handle.webhook_audit.record(WebhookAuditRecord {
                                    method: "POST",
                                    platform: "kick",
                                    outcome: WebhookOutcome::Accepted,
                                    status_code: 200,
                                    detail: Some(&detail),
                                    content_type: Some("application/json"),
                                    headers: &headers,
                                    body: &body,
                                });
                                let html = drain_table_swap(table.as_mut(), &cx).await;
                                let mut rendered_bytes = html.len();
                                if inspecting {
                                    let newest_id = app_handle
                                        .webhook_audit
                                        .summaries()
                                        .first()
                                        .expect("newest webhook summary exists")
                                        .id;
                                    let mut detail_view = pin!(
                                        webhook_audit_detail_view(&cx, newest_id, true)
                                            .expect("build webhook detail view")
                                    );
                                    let detail_first =
                                        poll_fn(|wcx| detail_view.as_mut().poll_first(wcx))
                                            .await
                                            .expect("render webhook detail view");
                                    rendered_bytes += detail_first.content.render(&cx).len();
                                }
                                total += started.elapsed();
                                assert!(!html.is_empty());
                                black_box(rendered_bytes);
                            }
                            total
                        })
                    });
                },
            );

            // Verify closed updates format zero payloads and inspecting formats only the selected one.
            runtime.block_on(async {
                let cx = Cx::new().with(app_handle.clone());
                let mut table = pin!(webhook_audit_table_view(&cx, true));
                let first = poll_fn(|wcx| table.as_mut().poll_first(wcx))
                    .await
                    .expect("render initial verification table");
                assert!(first.live);
                let _ = first.content.render(&cx);

                let (calls_before, bytes_before) = formatted_payload_stats();
                let seq = seq_counter.fetch_add(1, Ordering::Relaxed);
                let detail = format!("Verify #{seq}");
                app_handle.webhook_audit.record(WebhookAuditRecord {
                    method: "POST",
                    platform: "kick",
                    outcome: WebhookOutcome::Accepted,
                    status_code: 200,
                    detail: Some(&detail),
                    content_type: Some("application/json"),
                    headers: &headers,
                    body: &body,
                });
                let table_html = drain_table_swap(table.as_mut(), &cx).await;
                assert!(table_html.contains(&detail));
                assert!(!table_html.contains("synthetic payload item"));

                let (calls_after_table, bytes_after_table) = formatted_payload_stats();
                assert_eq!(
                    calls_after_table - calls_before,
                    0,
                    "closed-dialog table update must not parse any payloads"
                );
                assert_eq!(bytes_after_table - bytes_before, 0);

                if inspecting {
                    let newest_id = app_handle
                        .webhook_audit
                        .summaries()
                        .first()
                        .expect("newest webhook summary exists")
                        .id;
                    let mut detail_view = pin!(
                        webhook_audit_detail_view(&cx, newest_id, true)
                            .expect("build verification detail view")
                    );
                    let detail_html = poll_fn(|wcx| detail_view.as_mut().poll_first(wcx))
                        .await
                        .expect("render verification detail view")
                        .content
                        .render(&cx);
                    assert!(detail_html.contains("JSON · formatted"));
                    assert!(detail_html.contains("[redacted]"));
                    assert!(detail_html.contains("synthetic payload item"));
                    let (calls_after_open, bytes_after_open) = formatted_payload_stats();
                    assert_eq!(calls_after_open - calls_after_table, 1);
                    assert_eq!(bytes_after_open - bytes_after_table, body.len() as u64);
                }
            });

            drop(app_handle);
            let _ = std::fs::remove_file(&db_path);
            let _ = std::fs::remove_file(format!("{}-wal", db_path.display()));
            let _ = std::fs::remove_file(format!("{}-shm", db_path.display()));
        }
    }

    group.finish();
}
