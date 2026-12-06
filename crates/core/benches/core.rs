mod benchmarks;

use criterion::{Criterion, criterion_group, criterion_main};

// Run with `cargo bench -p rtmp-core --bench core`.
fn benchmark_core(criterion: &mut Criterion) {
    benchmarks::alert_validation::register(criterion);
    benchmarks::automation_compilation::register(criterion);
    benchmarks::chat_seen::register(criterion);
    benchmarks::preview_restart::register(criterion);
    benchmarks::relay_shutdown::register(criterion);
    benchmarks::settings_kdf::register(criterion);
    benchmarks::spam_window::register(criterion);
    benchmarks::srt_admission::register(criterion);
    benchmarks::srt_bridge::register(criterion);
}

criterion_group!(benches, benchmark_core);
criterion_main!(benches);
