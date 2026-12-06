use criterion::{BenchmarkId, Criterion, Throughput};
use rtmp_core::chat::automations::alerts;
use rtmp_core::config::ConfigHandle;
use rtmp_core::metrics::Metrics;
use rtmp_core::server::state::AppHandle;
use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;
use topcoat::router::{Router, RouterBuilderDiscoverExt};

const ASSET_SIZES: &[(&str, usize)] = &[("64KiB", 64 * 1024), ("10MiB", 10 * 1024 * 1024)];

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

fn synthetic_gif(size: usize, seed: u8) -> Vec<u8> {
    assert!(size >= 6);
    let mut bytes = vec![0u8; size];
    bytes[..6].copy_from_slice(b"GIF89a");
    for (idx, byte) in bytes[6..].iter_mut().enumerate() {
        *byte = seed.wrapping_add((idx as u8).wrapping_mul(31));
    }
    bytes
}

pub fn register(criterion: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("build tokio runtime");

    let temp_dir = TempDir::new("conditional-media");
    let config_path = temp_dir.path().join("config.sqlite3");
    let client = reqwest::Client::new();

    let (app_handle, local_addr, server_task) = runtime.block_on(async {
        let (config_handle, _config) = ConfigHandle::open(&config_path)
            .await
            .expect("open benchmark config db");
        let metrics = Arc::new(Metrics::default());
        let app_handle = AppHandle::new(metrics, config_handle, client.clone(), 1935)
            .await
            .expect("create app handle");
        let app = Router::builder()
            .discover()
            .with(app_handle.clone())
            .layer(topcoat::runtime::RuntimeLayer::new())
            .build();
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind benchmark listener");
        let local_addr = listener.local_addr().expect("listener local addr");
        let server_task = tokio::spawn(async move {
            let _ = topcoat::serve(listener, app).await;
        });
        (app_handle, local_addr, server_task)
    });

    let mut group = criterion.benchmark_group("bench_alert_media_revalidation");
    group.sample_size(10);
    group.warm_up_time(Duration::from_millis(300));
    group.measurement_time(Duration::from_secs(2));
    group.throughput(Throughput::Elements(1));

    for &(label, size) in ASSET_SIZES {
        let asset_name = format!("bench-{label}.gif");
        let asset_bytes = synthetic_gif(size, 7);
        let url = format!("http://{local_addr}/api/alerts/media?name={asset_name}");

        let etag = runtime.block_on(async {
            alerts::upload(
                app_handle.config.database(),
                asset_name.clone(),
                &asset_bytes,
            )
            .await
            .expect("upload benchmark media");

            let warm = client
                .get(&url)
                .send()
                .await
                .expect("warm alert media request");
            assert_eq!(warm.status(), reqwest::StatusCode::OK);
            let etag = warm
                .headers()
                .get(reqwest::header::ETAG)
                .expect("warm response has ETag")
                .to_str()
                .expect("ETag is valid ASCII")
                .to_owned();
            let body = warm.bytes().await.expect("read warm response body");
            assert_eq!(body.len(), asset_bytes.len());
            etag
        });

        group.bench_with_input(BenchmarkId::from_parameter(label), &size, |bencher, _| {
            bencher.iter_custom(|iters| {
                runtime.block_on(async {
                    let started = Instant::now();
                    for _ in 0..iters {
                        let response = client
                            .get(&url)
                            .header(reqwest::header::IF_NONE_MATCH, &etag)
                            .send()
                            .await
                            .expect("conditional alert media request");
                        assert_eq!(response.status(), reqwest::StatusCode::NOT_MODIFIED);
                        black_box(response.status());
                    }
                    started.elapsed()
                })
            });
        });

        // Verify replacement invalidates the previous validator and serves the new bytes.
        runtime.block_on(async {
            let replacement = synthetic_gif(size, 42);
            alerts::delete(app_handle.config.database(), &asset_name)
                .await
                .expect("delete benchmark media before replacement");
            alerts::upload(
                app_handle.config.database(),
                asset_name.clone(),
                &replacement,
            )
            .await
            .expect("upload replacement benchmark media");

            let stale = client
                .get(&url)
                .header(reqwest::header::IF_NONE_MATCH, &etag)
                .send()
                .await
                .expect("stale conditional request after replacement");
            assert_eq!(stale.status(), reqwest::StatusCode::OK);
            let new_etag = stale
                .headers()
                .get(reqwest::header::ETAG)
                .expect("replacement response has ETag")
                .to_str()
                .expect("replacement ETag is valid ASCII")
                .to_owned();
            assert_ne!(new_etag, etag);
            let body = stale.bytes().await.expect("read replacement response body");
            assert_eq!(body.as_ref(), replacement.as_slice());

            alerts::delete(app_handle.config.database(), &asset_name)
                .await
                .expect("cleanup benchmark media");
        });
    }

    group.finish();
    server_task.abort();
}
