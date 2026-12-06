use bytes::Bytes;
use criterion::{BatchSize, BenchmarkId, Criterion};
use futures_util::Stream;
use rtmp_core::metrics::Metrics;
use rtmp_core::server::srt::{SRT_BRIDGE_WRITE_TIMEOUT, forward_srt_packets};
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::AsyncWrite;
use tokio::sync::{Semaphore, mpsc};

const PACKET_RATES: &[u64] = &[200, 1_000, 5_000];
const FAIL_AFTER_PACKETS: usize = 8;
const PACKET_SIZE: usize = 1_316;
const REMAINING_STREAM_DURATION: Duration = Duration::from_millis(40);
const CHANNEL_CAPACITY: usize = 32;

type PacketResult = io::Result<(Instant, Bytes)>;

struct CountingPacketStream {
    rx: mpsc::Receiver<PacketResult>,
    reads: Arc<AtomicUsize>,
}

impl Stream for CountingPacketStream {
    type Item = PacketResult;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(item)) => {
                self.reads.fetch_add(1, Ordering::Relaxed);
                Poll::Ready(Some(item))
            }
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

struct FailingAfterWritesSink {
    remaining_ok_writes: usize,
}

impl FailingAfterWritesSink {
    fn new(ok_writes: usize) -> Self {
        Self {
            remaining_ok_writes: ok_writes,
        }
    }
}

impl AsyncWrite for FailingAfterWritesSink {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.remaining_ok_writes > 0 {
            self.remaining_ok_writes -= 1;
            Poll::Ready(Ok(buf.len()))
        } else {
            Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "simulated closed FFmpeg stdin",
            )))
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

async fn run_paced_publisher(tx: mpsc::Sender<PacketResult>, packet_rate: u64, payload: Bytes) {
    // Deliver the healthy prefix plus the first packet that hits the broken pipe immediately.
    for _ in 0..=FAIL_AFTER_PACKETS {
        if tx
            .send(Ok((Instant::now(), payload.clone())))
            .await
            .is_err()
        {
            return;
        }
    }

    // Keep publishing at `packet_rate` for the remaining stream duration.
    let started = Instant::now();
    let mut sent_after_failure = 0_u64;
    let mut ticker = tokio::time::interval(Duration::from_millis(1));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);

    loop {
        ticker.tick().await;
        let elapsed = started.elapsed();
        let bounded = elapsed.min(REMAINING_STREAM_DURATION);
        let target = ((bounded.as_nanos() * u128::from(packet_rate)) / 1_000_000_000) as u64;

        while sent_after_failure < target {
            if tx
                .send(Ok((Instant::now(), payload.clone())))
                .await
                .is_err()
            {
                return;
            }
            sent_after_failure += 1;
        }

        if elapsed >= REMAINING_STREAM_DURATION {
            break;
        }
    }
}

pub fn register(criterion: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");
    let payload = Bytes::from(vec![0x47_u8; PACKET_SIZE]);

    let mut group = criterion.benchmark_group("bench_srt_bridge_closed_stdin");
    group.sample_size(10);
    group.warm_up_time(Duration::from_millis(500));
    group.measurement_time(Duration::from_secs(2));

    for &packet_rate in PACKET_RATES {
        group.bench_with_input(
            BenchmarkId::from_parameter(packet_rate),
            &packet_rate,
            |bencher, &rate| {
                bencher.iter_batched(
                    || {
                        let semaphore = Arc::new(Semaphore::new(1));
                        let permit = semaphore
                            .clone()
                            .try_acquire_owned()
                            .expect("acquire initial SRT bridge permit");
                        let metrics = Arc::new(Metrics::default());
                        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
                        let reads = Arc::new(AtomicUsize::new(0));
                        let stream = CountingPacketStream {
                            rx,
                            reads: Arc::clone(&reads),
                        };
                        let sink = FailingAfterWritesSink::new(FAIL_AFTER_PACKETS);
                        (semaphore, permit, metrics, tx, stream, sink, reads)
                    },
                    |(semaphore, permit, metrics, tx, mut stream, mut sink, reads)| {
                        let payload = payload.clone();
                        runtime.block_on(async move {
                            let publisher = tokio::spawn(run_paced_publisher(tx, rate, payload));
                            let session = tokio::spawn(async move {
                                let _permit = permit;
                                forward_srt_packets(
                                    &mut stream,
                                    &mut sink,
                                    &metrics,
                                    SRT_BRIDGE_WRITE_TIMEOUT,
                                )
                                .await
                            });

                            let reacquired = semaphore
                                .acquire_owned()
                                .await
                                .expect("reacquire SRT bridge permit after failure");
                            drop(reacquired);

                            publisher.abort();
                            let _ = publisher.await;
                            let forwarded_bytes = session.await.expect("join SRT bridge session");
                            let excess_reads = reads
                                .load(Ordering::Relaxed)
                                .saturating_sub(FAIL_AFTER_PACKETS + 1);
                            (forwarded_bytes, excess_reads)
                        })
                    },
                    BatchSize::PerIteration,
                );
            },
        );
    }

    group.finish();
}
