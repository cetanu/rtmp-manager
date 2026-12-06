use criterion::{BatchSize, BenchmarkId, Criterion, Throughput};
use rtmp_core::chat::{IncomingChatMessage, Source, SpamKey, SpamWindow};
use std::hint::black_box;
use std::time::{Duration, Instant};

const ACTIVE_KEY_COUNTS: &[usize] = &[100, 1_000, 10_000];
const BATCH_SIZE: usize = 64;
const SPAM_WINDOW: Duration = Duration::from_secs(30);

fn synthetic_key(prefix: &str, index: usize) -> SpamKey {
    let message = IncomingChatMessage {
        source: Source::Twitch,
        external_id: format!("{prefix}-{index}"),
        author: format!("author-{index}"),
        user_id: Some(format!("user-{index}")),
        text: format!("message body {prefix} {index}"),
        parts: Vec::new(),
        avatar_url: None,
        sent_at: None,
    };
    SpamWindow::key_for(&message)
}

fn prefilled_window(active_keys: usize, base: Instant) -> SpamWindow {
    let mut window = SpamWindow::new(SPAM_WINDOW);
    for index in 0..active_keys {
        let key = synthetic_key("seed", index);
        window.record(key, base + Duration::from_micros(index as u64));
    }
    window
}

fn mixed_batch(active_keys: usize) -> Vec<SpamKey> {
    let mut batch = Vec::with_capacity(BATCH_SIZE);
    for index in 0..(BATCH_SIZE / 2) {
        // Repeated key from the prefilled set.
        batch.push(synthetic_key("seed", index % active_keys));
        // Fresh key not present in the prefilled set.
        batch.push(synthetic_key("fresh", index));
    }
    batch
}

pub fn register(criterion: &mut Criterion) {
    let mut group = criterion.benchmark_group("bench_spam_window_admission");
    group.sample_size(20);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(3));
    group.throughput(Throughput::Elements(BATCH_SIZE as u64));

    let base = Instant::now();
    let before_expiry = base + Duration::from_secs(10);
    let after_expiry = base + SPAM_WINDOW + Duration::from_secs(1);

    for &active_keys in ACTIVE_KEY_COUNTS {
        let template = prefilled_window(active_keys, base);
        let batch = mixed_batch(active_keys);

        group.bench_with_input(
            BenchmarkId::new("before_expiry", active_keys),
            &active_keys,
            |bencher, _| {
                bencher.iter_batched(
                    || (template.clone(), batch.clone()),
                    |(mut window, keys)| {
                        let mut admitted = 0usize;
                        let mut examined = 0usize;
                        for (offset, key) in keys.into_iter().enumerate() {
                            let (ok, inspected) = window
                                .admit(key, before_expiry + Duration::from_micros(offset as u64));
                            admitted += usize::from(ok);
                            examined += inspected;
                        }
                        black_box((admitted, examined, window.len()));
                    },
                    BatchSize::PerIteration,
                );
            },
        );

        group.bench_with_input(
            BenchmarkId::new("after_expiry", active_keys),
            &active_keys,
            |bencher, _| {
                bencher.iter_batched(
                    || (template.clone(), batch.clone()),
                    |(mut window, keys)| {
                        let mut admitted = 0usize;
                        let mut examined = 0usize;
                        for (offset, key) in keys.into_iter().enumerate() {
                            let (ok, inspected) = window
                                .admit(key, after_expiry + Duration::from_micros(offset as u64));
                            admitted += usize::from(ok);
                            examined += inspected;
                        }
                        black_box((admitted, examined, window.len()));
                    },
                    BatchSize::PerIteration,
                );
            },
        );
    }

    group.finish();
}
