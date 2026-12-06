mod benchmarks;

use criterion::{Criterion, criterion_group, criterion_main};

// Run with `cargo bench -p rtmp-web --bench web`.
fn benchmark_web(criterion: &mut Criterion) {
    benchmarks::automation_memory::register(criterion);
    benchmarks::chat_overlay::register(criterion);
    benchmarks::conditional_media::register(criterion);
    benchmarks::log_viewer::register(criterion);
    benchmarks::metrics_charts::register(criterion);
    benchmarks::preview_segments::register(criterion);
    benchmarks::webhook_inspector::register(criterion);
}

criterion_group!(benches, benchmark_web);
criterion_main!(benches);
