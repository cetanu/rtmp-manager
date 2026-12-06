use criterion::{BatchSize, BenchmarkId, Criterion};
use rtmp_core::server::relay::{RelayProcess, cancel_relays};
use std::time::Duration;
use tokio::sync::watch;

const TARGET_COUNTS: &[usize] = &[1, 5, 10];
const SIMULATED_EXIT_DELAY: Duration = Duration::from_millis(15);

fn spawn_simulated_relays(count: usize, exit_delay: Duration) -> Vec<RelayProcess> {
    (0..count)
        .map(|_| {
            let (cancel, mut cancel_rx) = watch::channel(false);
            let task = tokio::spawn(async move {
                let _ = cancel_rx.wait_for(|&cancelled| cancelled).await;
                tokio::time::sleep(exit_delay).await;
            });
            RelayProcess { cancel, task }
        })
        .collect()
}

pub fn register(criterion: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");

    let mut group = criterion.benchmark_group("bench_cancel_relays");
    group.sample_size(10);
    group.warm_up_time(Duration::from_millis(500));
    group.measurement_time(Duration::from_secs(2));

    for &target_count in TARGET_COUNTS {
        group.bench_with_input(
            BenchmarkId::from_parameter(target_count),
            &target_count,
            |bencher, &count| {
                bencher.iter_batched(
                    || {
                        runtime.block_on(async {
                            let relays = spawn_simulated_relays(count, SIMULATED_EXIT_DELAY);
                            tokio::task::yield_now().await;
                            relays
                        })
                    },
                    |relays| {
                        runtime.block_on(cancel_relays(relays));
                    },
                    BatchSize::PerIteration,
                );
            },
        );
    }

    group.finish();
}
