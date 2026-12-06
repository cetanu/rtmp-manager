use criterion::{BenchmarkId, Criterion, SamplingMode, Throughput};
use futures_util::future::try_join_all;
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

const SEGMENT_SIZES: &[(&str, usize)] = &[("1MiB", 1024 * 1024), ("8MiB", 8 * 1024 * 1024)];
const CLIENT_COUNTS: &[usize] = &[1, 16];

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

#[inline]
fn expected_segment_byte(seed: u8, offset: usize) -> u8 {
    if offset.is_multiple_of(188) {
        0x47
    } else {
        seed.wrapping_add(((offset as u64).wrapping_mul(31) ^ ((offset >> 8) as u64)) as u8)
    }
}

fn write_synthetic_segment(path: &Path, size: usize, seed: u8) {
    use std::io::Write;
    let file = std::fs::File::create(path).expect("create synthetic segment fixture");
    let mut writer = std::io::BufWriter::new(file);
    let mut chunk = vec![0u8; 64 * 1024];
    let mut written = 0usize;
    while written < size {
        let len = (size - written).min(chunk.len());
        for (idx, byte) in chunk[..len].iter_mut().enumerate() {
            *byte = expected_segment_byte(seed, written + idx);
        }
        writer
            .write_all(&chunk[..len])
            .expect("write synthetic segment chunk");
        written += len;
    }
    writer.flush().expect("flush synthetic segment fixture");
}

fn current_rss_bytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with("VmRSS:"))?;
    let kib = line.split_whitespace().nth(1)?.parse::<u64>().ok()?;
    Some(kib * 1024)
}

async fn verify_slow_clients_and_measure_rss(
    client: &reqwest::Client,
    url: &str,
    label: &str,
    segment_bytes: usize,
    seed: u8,
    clients: usize,
) {
    let idle_rss = current_rss_bytes();

    // Start all concurrent clients and read only the first body chunk from each,
    // holding the streams open to simulate slow-reading consumers.
    let mut active = try_join_all((0..clients).map(|_| async {
        let mut response = client
            .get(url)
            .send()
            .await
            .expect("send preview segment request");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "video/mp2t");
        assert_eq!(response.headers()["cache-control"], "no-store");

        let first_chunk = response
            .chunk()
            .await
            .expect("read first preview segment chunk")
            .expect("preview segment response must not be empty");
        assert!(!first_chunk.is_empty());
        Ok::<_, std::convert::Infallible>((response, first_chunk))
    }))
    .await
    .expect("all slow clients opened");

    tokio::time::sleep(Duration::from_millis(10)).await;
    let peak_rss = current_rss_bytes();

    if let (Some(idle), Some(peak)) = (idle_rss, peak_rss) {
        let delta = peak.saturating_sub(idle);
        eprintln!(
            "preview_segments [{label}, {clients} slow clients]: peak_rss_above_idle={:.2} MiB ({delta} B)",
            delta as f64 / (1024.0 * 1024.0)
        );
    }

    // Verify complete response bytes across all concurrent slow-reading clients
    // without buffering full segments on the client side.
    try_join_all(
        active
            .drain(..)
            .map(|(mut response, first_chunk)| async move {
                let mut offset = 0usize;
                for &byte in first_chunk.as_ref() {
                    assert_eq!(
                        byte,
                        expected_segment_byte(seed, offset),
                        "segment byte mismatch at offset {offset}"
                    );
                    offset += 1;
                }
                while let Some(chunk) = response
                    .chunk()
                    .await
                    .expect("read subsequent preview segment chunk")
                {
                    for &byte in chunk.as_ref() {
                        assert_eq!(
                            byte,
                            expected_segment_byte(seed, offset),
                            "segment byte mismatch at offset {offset}"
                        );
                        offset += 1;
                    }
                }
                assert_eq!(
                    offset, segment_bytes,
                    "complete segment byte count mismatch"
                );
                Ok::<_, std::convert::Infallible>(())
            }),
    )
    .await
    .expect("all slow clients verified complete segment bytes");
}

pub fn register(criterion: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("build tokio runtime");

    let temp_dir = TempDir::new("preview-segments");
    let config_path = temp_dir.path().join("config.sqlite3");
    let client = reqwest::Client::builder()
        .pool_max_idle_per_host(16)
        .build()
        .expect("build benchmark reqwest client");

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

    let mut group = criterion.benchmark_group("bench_preview_segment_response");
    group.sampling_mode(SamplingMode::Flat);
    group.sample_size(10);
    group.warm_up_time(Duration::from_millis(200));
    group.measurement_time(Duration::from_millis(600));

    for (size_idx, &(label, segment_bytes)) in SEGMENT_SIZES.iter().enumerate() {
        let segment_name = format!("segment_{size_idx:06}.ts");
        let segment_path = app_handle
            .stream
            .preview_file(&segment_name)
            .expect("valid benchmark segment path");
        let seed = 17u8.wrapping_add(size_idx as u8);
        write_synthetic_segment(&segment_path, segment_bytes, seed);
        let url = format!("http://{local_addr}/api/preview/{segment_name}");

        for &clients in CLIENT_COUNTS {
            // Verify full-body correctness and report peak RSS while all clients are slow-reading.
            runtime.block_on(verify_slow_clients_and_measure_rss(
                &client,
                &url,
                label,
                segment_bytes,
                seed,
                clients,
            ));

            group.throughput(Throughput::Elements(clients as u64));
            group.bench_with_input(
                BenchmarkId::new(label, format!("{clients}clients")),
                &(segment_bytes, clients),
                |bencher, &(_, client_count)| {
                    bencher.iter_custom(|iters| {
                        runtime.block_on(async {
                            let mut total_ttfb = Duration::ZERO;
                            for _ in 0..iters {
                                let started = Instant::now();
                                let responses = try_join_all((0..client_count).map(|_| async {
                                    let mut response = client
                                        .get(&url)
                                        .send()
                                        .await
                                        .expect("send preview segment request");
                                    assert_eq!(response.status(), reqwest::StatusCode::OK);
                                    let first_chunk = response
                                        .chunk()
                                        .await
                                        .expect("read first chunk")
                                        .expect("non-empty first chunk");
                                    black_box(first_chunk.len());
                                    Ok::<_, std::convert::Infallible>(response)
                                }))
                                .await
                                .expect("all clients received first body bytes");
                                total_ttfb += started.elapsed();

                                // Release open connections before the next iteration.
                                drop(responses);
                                tokio::task::yield_now().await;
                            }
                            total_ttfb
                        })
                    });
                },
            );
        }
    }

    group.finish();
    server_task.abort();
}
