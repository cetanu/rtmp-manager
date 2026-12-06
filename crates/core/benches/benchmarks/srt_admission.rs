use criterion::{BatchSize, BenchmarkId, Criterion};
use rtmp_core::config::MAX_TARGET_COUNT;
use rtmp_core::server::srt::serve_srt_incoming;
use srt_tokio::{SrtListener, SrtSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;

const REQUEST_COUNTS: &[usize] = &[2, 4, 8];
const STREAM_KEY: &str = "bench-srt-admission-key";
const RESPONSE_TIMEOUT: Duration = Duration::from_millis(50);

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub fn register(criterion: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");

    let mut group = criterion.benchmark_group("bench_srt_admission_at_capacity");
    group.sample_size(10);
    group.warm_up_time(Duration::from_millis(500));
    group.measurement_time(Duration::from_secs(2));

    for &request_count in REQUEST_COUNTS {
        group.bench_with_input(
            BenchmarkId::from_parameter(request_count),
            &request_count,
            |bencher, &count| {
                bencher.iter_batched(
                    || {
                        runtime.block_on(async {
                            let udp = UdpSocket::bind("127.0.0.1:0")
                                .await
                                .expect("bind ephemeral UDP socket");
                            let local_addr = udp.local_addr().expect("read local UDP addr");
                            let (listener, incoming) = SrtListener::builder()
                                .latency(Duration::from_millis(20))
                                .socket(udp)
                                .bind(local_addr)
                                .await
                                .expect("bind SRT listener");

                            let slots = Arc::new(Semaphore::new(MAX_TARGET_COUNT));
                            let held_permits: Vec<OwnedSemaphorePermit> = (0..MAX_TARGET_COUNT)
                                .map(|_| {
                                    slots
                                        .clone()
                                        .try_acquire_owned()
                                        .expect("acquire initial FFmpeg slot")
                                })
                                .collect();

                            let sessions_started = Arc::new(AtomicUsize::new(0));
                            let session_started_notify = Arc::new(Notify::new());
                            let started_for_task = Arc::clone(&sessions_started);
                            let notify_for_task = Arc::clone(&session_started_notify);

                            let server_task = tokio::spawn(serve_srt_incoming(
                                incoming,
                                Arc::clone(&slots),
                                || STREAM_KEY.to_owned(),
                                move |socket, _stream_key, _client_ip, slot| {
                                    let started = Arc::clone(&started_for_task);
                                    let notify = Arc::clone(&notify_for_task);
                                    async move {
                                        let _slot = slot;
                                        started.fetch_add(1, Ordering::SeqCst);
                                        notify.notify_waiters();
                                        drop(socket);
                                    }
                                },
                            ));

                            tokio::task::yield_now().await;

                            (
                                local_addr,
                                listener,
                                AbortOnDrop(server_task),
                                held_permits,
                                sessions_started,
                                session_started_notify,
                            )
                        })
                    },
                    |(
                        local_addr,
                        listener,
                        server_guard,
                        mut held_permits,
                        sessions_started,
                        session_started_notify,
                    )| {
                        runtime.block_on(async move {
                            let mut rejected = 0_usize;
                            let mut timed_out = 0_usize;
                            let mut waiting_sockets = Vec::new();

                            for _ in 0..count {
                                match tokio::time::timeout(
                                    RESPONSE_TIMEOUT,
                                    SrtSocket::builder().call(local_addr, Some(STREAM_KEY)),
                                )
                                .await
                                {
                                    Ok(Ok(socket)) => waiting_sockets.push(socket),
                                    Ok(Err(_)) => rejected += 1,
                                    Err(_) => timed_out += 1,
                                }
                            }

                            let accepted_without_bridge = waiting_sockets
                                .len()
                                .saturating_sub(sessions_started.load(Ordering::SeqCst));
                            drop(waiting_sockets);

                            // Release one slot and verify the next eligible connection can use it.
                            drop(held_permits.pop());

                            let recovered = match tokio::time::timeout(
                                RESPONSE_TIMEOUT,
                                SrtSocket::builder().call(local_addr, Some(STREAM_KEY)),
                            )
                            .await
                            {
                                Ok(Ok(socket)) => {
                                    let started = sessions_started.load(Ordering::SeqCst) > 0
                                        || tokio::time::timeout(
                                            RESPONSE_TIMEOUT,
                                            session_started_notify.notified(),
                                        )
                                        .await
                                        .is_ok();
                                    drop(socket);
                                    started
                                }
                                _ => false,
                            };

                            (
                                rejected,
                                accepted_without_bridge,
                                timed_out,
                                recovered,
                                server_guard,
                                listener,
                                held_permits,
                            )
                        })
                    },
                    BatchSize::PerIteration,
                );
            },
        );
    }

    group.finish();
}
