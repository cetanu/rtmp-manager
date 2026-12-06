use criterion::{Criterion, criterion_group, criterion_main};

// Run with `cargo bench -p rtmp-core --bench core`.
fn benchmark_core(_criterion: &mut Criterion) {
    // Register core workloads here as needed.
}

criterion_group!(benches, benchmark_core);
criterion_main!(benches);
