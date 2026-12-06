use criterion::{BenchmarkId, Criterion, Throughput};
use rtmp_core::log_buffer::{self, LogBuffer, LogEntry};
use rtmp_web::web::components::log_viewer::system_log_stream_view;
use std::future::poll_fn;
use std::hint::black_box;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};
use topcoat::context::Cx;
use topcoat::view::View;

const VIEWER_COUNTS: &[usize] = &[1, 4];
const INDIVIDUAL_ENTRIES: usize = 32;
const BURST_ENTRIES: usize = log_buffer::CAPACITY + 100;

#[derive(Clone, Copy)]
enum Workload {
    Individual(usize),
    Burst(usize),
}

impl Workload {
    fn label(self) -> &'static str {
        match self {
            Self::Individual(_) => "individual",
            Self::Burst(_) => "burst",
        }
    }

    fn entries(self) -> usize {
        match self {
            Self::Individual(count) | Self::Burst(count) => count,
        }
    }
}

fn synthetic_entry(seq: usize) -> LogEntry {
    let level = match seq % 10 {
        0 => "ERROR",
        1 | 2 => "WARN",
        _ => "INFO",
    };
    LogEntry {
        id: 0,
        timestamp_ms: 1_700_000_000_000 + (seq as u128) * 1_000,
        level: level.to_owned(),
        target: "rtmp_core::server".to_owned(),
        message: format!("Synthetic live log event #{seq} with payload details"),
    }
}

fn prefilled_buffer() -> Arc<LogBuffer> {
    let buffer = Arc::new(LogBuffer::new());
    for seq in 0..log_buffer::CAPACITY {
        buffer.push(synthetic_entry(seq));
    }
    buffer
}

fn format_expected_line(entry: &LogEntry) -> String {
    format!(
        "{} {:5} {} — {}",
        rtmp_core::util::format_time_compact(entry.timestamp_ms),
        entry.level,
        entry.target,
        entry.message,
    )
}

fn extract_rendered_lines(html: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut rest = html;
    while let Some(pos) = rest.find("<div class=\"text-") {
        let after_open = &rest[pos..];
        let Some(gt) = after_open.find('>') else {
            break;
        };
        let content_start = &after_open[gt + 1..];
        let Some(end) = content_start.find("</div>") else {
            break;
        };
        lines.push(&content_start[..end]);
        rest = &content_start[end + "</div>".len()..];
    }
    lines
}

async fn drain_viewer<V: View>(
    mut view: Pin<&mut V>,
    cx: &Cx,
    last_html: &mut String,
) -> (usize, usize) {
    tokio::task::unconstrained(async {
        let noop_waker = Waker::noop();
        let mut noop_cx = Context::from_waker(noop_waker);
        let mut swaps = 0usize;
        let mut rendered_bytes = 0usize;
        loop {
            match view.as_mut().poll_swap(&mut noop_cx) {
                Poll::Ready(Ok(Some(swap))) => {
                    *last_html = swap.replacement.render(cx);
                    rendered_bytes += last_html.len();
                    swaps += 1;
                }
                Poll::Ready(Ok(None)) | Poll::Pending => break,
                Poll::Ready(Err(error)) => panic!("log viewer swap failed: {error:#}"),
            }
        }
        (swaps, rendered_bytes)
    })
    .await
}

async fn run_workload(
    buffer: &Arc<LogBuffer>,
    viewer_count: usize,
    workload: Workload,
    verify_tail: bool,
) -> (Duration, usize, usize) {
    let cx = Cx::new();
    let mut viewers = Vec::with_capacity(viewer_count);
    let mut last_htmls = Vec::with_capacity(viewer_count);
    for _ in 0..viewer_count {
        let mut view = Box::pin(system_log_stream_view(&cx, Arc::clone(buffer), true));
        let first = poll_fn(|wcx| view.as_mut().poll_first(wcx))
            .await
            .expect("render initial log viewer");
        assert!(first.live);
        last_htmls.push(first.content.render(&cx));
        viewers.push(view);
    }

    let started = Instant::now();
    let mut total_swaps = 0usize;
    let mut total_bytes = 0usize;

    match workload {
        Workload::Individual(entries) => {
            for offset in 0..entries {
                buffer.push(synthetic_entry(log_buffer::CAPACITY + offset));
                for (view, html) in viewers.iter_mut().zip(last_htmls.iter_mut()) {
                    let (swaps, bytes) = drain_viewer(view.as_mut(), &cx, html).await;
                    total_swaps += swaps;
                    total_bytes += bytes;
                }
            }
        }
        Workload::Burst(entries) => {
            for offset in 0..entries {
                buffer.push(synthetic_entry(log_buffer::CAPACITY + offset));
            }
            for (view, html) in viewers.iter_mut().zip(last_htmls.iter_mut()) {
                let (swaps, bytes) = drain_viewer(view.as_mut(), &cx, html).await;
                total_swaps += swaps;
                total_bytes += bytes;
            }
        }
    }

    let elapsed = started.elapsed();

    if verify_tail {
        let expected: Vec<String> = buffer.snapshot().iter().map(format_expected_line).collect();
        assert_eq!(expected.len(), log_buffer::CAPACITY);
        for html in &last_htmls {
            let actual = extract_rendered_lines(html);
            assert_eq!(actual.len(), expected.len());
            for (actual_line, expected_line) in actual.iter().zip(expected.iter()) {
                assert_eq!(*actual_line, expected_line.as_str());
            }
        }
    }

    (elapsed, total_swaps, total_bytes)
}

pub fn register(criterion: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");

    let mut group = criterion.benchmark_group("bench_live_log_burst");
    group.sample_size(10);
    group.warm_up_time(Duration::from_millis(300));
    group.measurement_time(Duration::from_secs(2));

    let workloads = [
        Workload::Individual(INDIVIDUAL_ENTRIES),
        Workload::Burst(BURST_ENTRIES),
    ];

    for workload in workloads {
        group.throughput(Throughput::Elements(workload.entries() as u64));
        for &viewers in VIEWER_COUNTS {
            group.bench_with_input(
                BenchmarkId::new(
                    format!("{}_{}", workload.label(), workload.entries()),
                    format!("viewers_{viewers}"),
                ),
                &(workload, viewers),
                |bencher, &(workload, viewers)| {
                    bencher.iter_custom(|iters| {
                        let mut total = Duration::ZERO;
                        for _ in 0..iters {
                            let buffer = prefilled_buffer();
                            let (elapsed, swaps, bytes) =
                                runtime.block_on(run_workload(&buffer, viewers, workload, false));
                            total += elapsed;
                            black_box((swaps, bytes));
                        }
                        total
                    });
                },
            );

            // Verify final visible tail matches the buffer exactly.
            let buffer = prefilled_buffer();
            let _ = runtime.block_on(run_workload(&buffer, viewers, workload, true));
        }
    }

    group.finish();
}
