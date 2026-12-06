use super::state::AppHandle;
use crate::util::{redact_secrets, secure_token_matches};
use anyhow::{Context, Result};
use futures_util::StreamExt;
use srt_tokio::access::{RejectReason, ServerRejectReason};
use srt_tokio::{SrtIncoming, SrtListener, SrtSocket};
use std::future::Future;
use std::net::SocketAddr;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::{error, info, warn};

/// Extracts the stream key from a supported SRT stream ID.
///
/// Supports Haivision access control syntax:
/// - `#!::r=live,m=publish,u=<key>`
/// - `#!::u=<key>,r=live`
/// - `#!::r=live/<key>,m=publish`
///
/// As well as raw key inputs and URL path styles:
/// - `<key>`
/// - `live/<key>`
/// - `key=<key>`
/// - `u=<key>`
pub fn parse_srt_stream_id(stream_id: &str) -> Option<&str> {
    let trimmed = stream_id.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(haivision) = trimmed.strip_prefix("#!::") {
        let mut u_val = None;
        let mut r_val = None;
        for part in haivision.split(',') {
            let part = part.trim();
            if let Some((k, v)) = part.split_once('=') {
                let k = k.trim();
                let v = v.trim();
                if k.eq_ignore_ascii_case("u") {
                    u_val = Some(v);
                } else if k.eq_ignore_ascii_case("r") {
                    r_val = Some(v);
                }
            }
        }
        return u_val
            .or_else(|| r_val.and_then(|resource| resource.strip_prefix("live/")))
            .filter(|key| !key.is_empty());
    }

    trimmed
        .strip_prefix("key=")
        .or_else(|| trimmed.strip_prefix("u="))
        .or_else(|| trimmed.strip_prefix("live/"))
        .or(Some(trimmed))
        .filter(|key| !key.is_empty())
}

/// Validates whether an incoming SRT `streamid` matches the expected stream key.
pub fn validate_srt_stream_id(stream_id: &str, expected_stream_key: &str) -> bool {
    if expected_stream_key.is_empty() {
        return false;
    }
    parse_srt_stream_id(stream_id)
        .is_some_and(|candidate| secure_token_matches(expected_stream_key, candidate))
}

/// Runs the SRT ingest listener on the given UDP bind address.
pub async fn run_srt_server(
    bind_addr: SocketAddr,
    internal_rtmp_addr: SocketAddr,
    app: AppHandle,
) -> Result<()> {
    info!(bind = %bind_addr, "Listening for SRT stream ingest on {bind_addr}");
    let builder = SrtListener::builder().latency(Duration::from_millis(200));
    let (_listener, incoming) = builder
        .bind(bind_addr)
        .await
        .with_context(|| format!("Failed to bind SRT ingest listener on {bind_addr}"))?;

    let config = app.config.clone();
    let metrics = app.metrics.clone();
    serve_srt_incoming(
        incoming,
        Arc::clone(&super::relay::FFMPEG_SLOTS),
        move || config.get().server.ingest_stream_key.clone(),
        move |socket, stream_key, client_ip, slot| {
            let metrics = Arc::clone(&metrics);
            async move {
                let _slot = slot;
                handle_srt_session(socket, internal_rtmp_addr, stream_key, client_ip, metrics)
                    .await;
            }
        },
    )
    .await;

    warn!("SRT ingest listener stream ended; SRT ingest is no longer accepting connections");
    Ok(())
}

/// Serves incoming SRT connection requests with stream-key authentication and
/// bounded FFmpeg bridge slot admission before confirming connections.
pub async fn serve_srt_incoming<K, H, Fut>(
    mut incoming: SrtIncoming,
    slots: Arc<Semaphore>,
    mut expected_stream_key: K,
    mut on_session: H,
) where
    K: FnMut() -> String,
    H: FnMut(SrtSocket, String, SocketAddr, OwnedSemaphorePermit) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    while let Some(request) = incoming.incoming().next().await {
        let expected_stream_key = expected_stream_key();
        admit_srt_request(request, &slots, &expected_stream_key, &mut on_session).await;
    }
}

async fn admit_srt_request<H, Fut>(
    request: srt_tokio::ConnectionRequest,
    slots: &Arc<Semaphore>,
    expected_stream_key: &str,
    on_session: &mut H,
) where
    H: FnMut(SrtSocket, String, SocketAddr, OwnedSemaphorePermit) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let client_ip = request.remote();
    let stream_id = request.stream_id().map(|s| s.as_str()).unwrap_or_default();

    // Never log the raw stream_id: it carries the secret stream key.
    info!(
        client_ip = %client_ip,
        has_stream_id = !stream_id.is_empty(),
        "Client connecting to SRT Ingest"
    );

    if !validate_srt_stream_id(stream_id, expected_stream_key) {
        warn!(
            client_ip = %client_ip,
            "Rejected SRT publish with invalid stream key"
        );
        let _ = request
            .reject(RejectReason::Server(ServerRejectReason::Unauthorized))
            .await;
        return;
    }

    // Reserve a shared FFmpeg bridge slot before confirming the handshake so
    // capacity exhaustion rejects promptly without stalling the listener or
    // queuing unbounded pending connection tasks.
    let slot = match slots.clone().try_acquire_owned() {
        Ok(slot) => slot,
        Err(error) => {
            warn!(
                %error,
                client_ip = %client_ip,
                "Rejecting SRT ingest: server overloaded"
            );
            let _ = request
                .reject(RejectReason::Server(ServerRejectReason::Overload))
                .await;
            return;
        }
    };

    match request.accept(None).await {
        Ok(socket) => {
            info!(client_ip = %client_ip, "SRT stream accepted from client");
            let stream_key = expected_stream_key.to_owned();
            tokio::spawn(on_session(socket, stream_key, client_ip, slot));
        }
        Err(error) => {
            drop(slot);
            error!(%error, client_ip = %client_ip, "Failed to accept SRT connection");
        }
    }
}

pub const SRT_BRIDGE_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const SRT_BRIDGE_SHUTDOWN_GRACE: Duration = Duration::from_secs(3);

/// Forwards packets from an SRT packet stream into the bridge FFmpeg stdin.
pub async fn forward_srt_packets<S, T, B, E, W>(
    packets: &mut S,
    writer: &mut W,
    metrics: &crate::metrics::Metrics,
    write_timeout: Duration,
) -> u64
where
    S: futures_util::Stream<Item = std::result::Result<(T, B), E>> + Unpin,
    B: AsRef<[u8]>,
    E: std::fmt::Display,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut total_bytes = 0_u64;
    while let Some(packet) = packets.next().await {
        match packet {
            Ok((_instant, bytes)) => {
                let bytes = bytes.as_ref();

                // Bound stdin backpressure so a stalled ffmpeg can't stall SRT forever,
                // and stop immediately if FFmpeg closes stdin (e.g. BrokenPipe).
                match tokio::time::timeout(write_timeout, writer.write_all(bytes)).await {
                    Ok(Ok(())) => {
                        total_bytes = total_bytes.saturating_add(bytes.len() as u64);
                        metrics.add_ingest_bytes(bytes.len() as u64);
                    }
                    Ok(Err(error)) => {
                        tracing::warn!(%error, "SRT bridge stdin write failed");
                        break;
                    }
                    Err(error) => {
                        tracing::warn!(%error, "SRT bridge stdin write timed out");
                        break;
                    }
                }
            }
            Err(error) => {
                tracing::warn!(%error, "SRT socket read error");
                break;
            }
        }
    }
    total_bytes
}

/// Bridges an active SRT MPEG-TS stream into the local RTMP multiplexer.
async fn handle_srt_session(
    socket: SrtSocket,
    internal_rtmp_addr: SocketAddr,
    stream_key: String,
    client_ip: SocketAddr,
    metrics: std::sync::Arc<crate::metrics::Metrics>,
) {
    info!(client_ip = %client_ip, "Starting SRT ingest session bridge");
    // Note: the stream key appears in the ffmpeg argv (visible via `ps`).
    // This is a known limitation of the internal RTMP bridge; the key is
    // redacted from all logs via `redact_secrets`.
    let rtmp_target = format!("rtmp://{internal_rtmp_addr}/live/{stream_key}");
    let bridge_child = match tokio::process::Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "warning",
            "-fflags",
            "+genpts",
            "-i",
            "pipe:0",
            "-c",
            "copy",
            "-f",
            "flv",
            &rtmp_target,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            error!(%error, "Failed to spawn internal FFmpeg SRT-to-RTMP remux bridge");
            return;
        }
    };

    let secrets = [rtmp_target, stream_key];
    bridge_srt_to_child(
        socket,
        bridge_child,
        secrets,
        client_ip,
        metrics,
        SRT_BRIDGE_WRITE_TIMEOUT,
        SRT_BRIDGE_SHUTDOWN_GRACE,
    )
    .await;
}

async fn bridge_srt_to_child<S, T, B, E>(
    mut socket: S,
    mut bridge_child: tokio::process::Child,
    secrets: [String; 2],
    client_ip: SocketAddr,
    metrics: std::sync::Arc<crate::metrics::Metrics>,
    write_timeout: Duration,
    shutdown_grace: Duration,
) where
    S: futures_util::Stream<Item = std::result::Result<(T, B), E>> + Unpin,
    B: AsRef<[u8]>,
    E: std::fmt::Display,
{
    let mut stdin = match require_piped_stdin(bridge_child.stdin.take()) {
        Ok(stdin) => stdin,
        Err(error) => {
            error!(%error, "SRT bridge FFmpeg did not provide a piped stdin");
            return;
        }
    };

    let stderr_task = bridge_child.stderr.take().map(|stderr| {
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => {
                        let detail = redact_secrets(&line, &secrets);
                        let trimmed = detail.trim();
                        if !trimmed.is_empty() {
                            tracing::warn!(detail = %trimmed, "SRT bridge FFmpeg diagnostic");
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        tracing::warn!(%error, "SRT bridge FFmpeg stderr read error");
                        break;
                    }
                }
            }
        })
    });

    let total_bytes = forward_srt_packets(&mut socket, &mut stdin, &metrics, write_timeout).await;

    drop(stdin);
    info!(
        client_ip = %client_ip,
        total_bytes,
        "SRT client stream stopped publishing"
    );

    // Graceful shutdown first, then kill, both bounded so the task can't leak.
    let _ = tokio::time::timeout(shutdown_grace, bridge_child.wait()).await;
    let _ = bridge_child.start_kill();
    match tokio::time::timeout(Duration::from_secs(5), bridge_child.wait()).await {
        Ok(_) => {}
        Err(_) => {
            warn!("SRT bridge FFmpeg did not exit after kill; dropping (kill_on_drop)");
        }
    }

    if let Some(task) = stderr_task {
        // Bound stderr drain so a hung pipe can't leak the bridge task.
        match tokio::time::timeout(Duration::from_secs(5), task).await {
            Ok(Ok(())) => {}
            Ok(Err(join_error)) => {
                warn!(%join_error, "SRT bridge stderr task failed");
            }
            Err(_) => {
                warn!("SRT bridge stderr drain timed out");
            }
        }
    }

    info!(client_ip = %client_ip, "SRT ingest session ended");
}

fn require_piped_stdin<T>(stdin: Option<T>) -> Result<T> {
    stdin.context("FFmpeg stdin was not piped")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_haivision_stream_id() {
        assert!(validate_srt_stream_id(
            "#!::r=live,m=publish,u=my-secret-key",
            "my-secret-key"
        ));
        assert!(validate_srt_stream_id(
            "#!::u=my-secret-key,r=live,m=publish",
            "my-secret-key"
        ));
        assert!(validate_srt_stream_id(
            "#!::r=live/my-secret-key,m=publish",
            "my-secret-key"
        ));
        assert!(validate_srt_stream_id(
            "#!:: r=live , m=publish , u=my-secret-key ",
            "my-secret-key"
        ));
        assert!(!validate_srt_stream_id(
            "#!::r=live,m=publish,u=wrong-key",
            "my-secret-key"
        ));
    }

    #[test]
    fn parses_plain_and_path_stream_ids() {
        assert!(validate_srt_stream_id("my-secret-key", "my-secret-key"));
        assert!(validate_srt_stream_id(
            "live/my-secret-key",
            "my-secret-key"
        ));
        assert!(validate_srt_stream_id("key=my-secret-key", "my-secret-key"));
        assert!(validate_srt_stream_id("u=my-secret-key", "my-secret-key"));
        assert!(!validate_srt_stream_id("wrong-key", "my-secret-key"));
        assert!(!validate_srt_stream_id(
            "monkey=my-secret-key",
            "my-secret-key"
        ));
        assert!(!validate_srt_stream_id(
            "prefix:u=my-secret-key",
            "my-secret-key"
        ));
        assert!(!validate_srt_stream_id("", "my-secret-key"));
        assert!(!validate_srt_stream_id("my-secret-key", ""));
    }

    #[tokio::test]
    async fn srt_listener_accepts_valid_and_rejects_invalid_stream_id() {
        let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let local_addr = udp.local_addr().unwrap();
        let (_listener, mut incoming) = SrtListener::builder()
            .socket(udp)
            .bind(local_addr)
            .await
            .unwrap();

        let server_task = tokio::spawn(async move {
            while let Some(request) = incoming.incoming().next().await {
                let stream_id = request.stream_id().map(|s| s.as_str()).unwrap_or_default();
                if validate_srt_stream_id(stream_id, "correct-key") {
                    let _socket = request.accept(None).await.unwrap();
                } else {
                    let _ = request
                        .reject(RejectReason::Server(ServerRejectReason::Unauthorized))
                        .await;
                }
            }
        });

        let rejected = SrtSocket::builder()
            .call(local_addr, Some("#!::r=live,m=publish,u=bad-key"))
            .await;
        assert!(rejected.is_err());

        let accepted = SrtSocket::builder()
            .call(local_addr, Some("#!::r=live,m=publish,u=correct-key"))
            .await;
        assert!(accepted.is_ok());

        server_task.abort();
    }

    #[tokio::test]
    async fn srt_stream_transmits_data() {
        use bytes::Bytes;
        use std::time::Instant;

        let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let local_addr = udp.local_addr().unwrap();
        let (_listener, mut incoming) = SrtListener::builder()
            .socket(udp)
            .bind(local_addr)
            .await
            .unwrap();

        let server_task = tokio::spawn(async move {
            let mut total_bytes = 0_u64;
            if let Some(request) = incoming.incoming().next().await {
                let mut socket = request.accept(None).await.unwrap();
                while let Some(Ok((_instant, bytes))) = socket.next().await {
                    total_bytes += bytes.len() as u64;
                }
            }
            total_bytes
        });

        let mut client = SrtSocket::builder()
            .call(local_addr, Some("correct-key"))
            .await
            .unwrap();

        let payload = Bytes::from_static(b"test-mpegts-packet-data");
        let payload_len = payload.len() as u64;
        client
            .try_send(Instant::now(), payload)
            .expect("send packet");
        let _ = client.close_and_finish().await;

        assert_eq!(server_task.await.unwrap(), payload_len);
    }

    mod bridge_forwarding_tests {
        use super::*;
        use bytes::Bytes;
        use futures_util::Stream;
        use std::io;
        use std::pin::Pin;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::task::{Context, Poll, Waker};
        use std::time::Instant;
        use tokio::io::AsyncWrite;
        use tokio::sync::{Semaphore, mpsc};

        type TestPacket = io::Result<(Instant, Bytes)>;

        struct CountingStream {
            rx: mpsc::Receiver<TestPacket>,
            reads: Arc<AtomicUsize>,
        }

        impl Stream for CountingStream {
            type Item = TestPacket;

            fn poll_next(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<Option<Self::Item>> {
                match self.rx.poll_recv(cx) {
                    Poll::Ready(Some(item)) => {
                        self.reads.fetch_add(1, Ordering::SeqCst);
                        Poll::Ready(Some(item))
                    }
                    Poll::Ready(None) => Poll::Ready(None),
                    Poll::Pending => Poll::Pending,
                }
            }
        }

        struct FailAfterWritesSink {
            remaining_ok: usize,
            received: Vec<u8>,
        }

        impl AsyncWrite for FailAfterWritesSink {
            fn poll_write(
                mut self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                if self.remaining_ok > 0 {
                    self.remaining_ok -= 1;
                    self.received.extend_from_slice(buf);
                    Poll::Ready(Ok(buf.len()))
                } else {
                    Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "ffmpeg closed stdin",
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

        struct StallAfterWritesSink {
            remaining_ok: usize,
        }

        impl AsyncWrite for StallAfterWritesSink {
            fn poll_write(
                mut self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                if self.remaining_ok > 0 {
                    self.remaining_ok -= 1;
                    Poll::Ready(Ok(buf.len()))
                } else {
                    Poll::Pending
                }
            }

            fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }

            fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        struct GatedSink {
            gate: Arc<AtomicBool>,
            waker: Arc<parking_lot::Mutex<Option<Waker>>>,
            received: Vec<u8>,
        }

        impl AsyncWrite for GatedSink {
            fn poll_write(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                if !self.gate.load(Ordering::SeqCst) {
                    *self.waker.lock() = Some(cx.waker().clone());
                    return Poll::Pending;
                }
                // Write a partial chunk (up to 4 bytes) to also exercise `write_all` loops.
                let chunk_len = buf.len().min(4);
                self.received.extend_from_slice(&buf[..chunk_len]);
                Poll::Ready(Ok(chunk_len))
            }

            fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }

            fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        #[tokio::test]
        async fn forward_srt_packets_stops_on_write_error_and_releases_permit_while_publisher_active()
         {
            let semaphore = Arc::new(Semaphore::new(1));
            let permit = semaphore.clone().acquire_owned().await.unwrap();
            let metrics = Arc::new(crate::metrics::Metrics::default());
            let (tx, rx) = mpsc::channel(8);
            let reads = Arc::new(AtomicUsize::new(0));
            let mut stream = CountingStream {
                rx,
                reads: Arc::clone(&reads),
            };
            let mut sink = FailAfterWritesSink {
                remaining_ok: 3,
                received: Vec::new(),
            };

            let publisher = tokio::spawn(async move {
                let mut seq = 0_u32;
                loop {
                    let payload = Bytes::from(format!("pkt-{seq:04}"));
                    seq = seq.wrapping_add(1);
                    if tx.send(Ok((Instant::now(), payload))).await.is_err() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            });

            let metrics_for_task = Arc::clone(&metrics);
            let session = tokio::spawn(async move {
                let _permit = permit;
                let total = forward_srt_packets(
                    &mut stream,
                    &mut sink,
                    &metrics_for_task,
                    Duration::from_secs(5),
                )
                .await;
                (total, sink.received)
            });

            let reacquired =
                tokio::time::timeout(Duration::from_secs(1), semaphore.clone().acquire_owned())
                    .await
                    .expect("permit must be released promptly after BrokenPipe")
                    .expect("semaphore open");
            drop(reacquired);

            let (total_bytes, received) = session.await.unwrap();
            publisher.abort();
            let _ = publisher.await;

            assert_eq!(
                reads.load(Ordering::SeqCst),
                4,
                "no excess reads after first failed write"
            );
            assert_eq!(received, b"pkt-0000pkt-0001pkt-0002");
            assert_eq!(total_bytes, 24);
            assert_eq!(metrics.current_ingest_bytes(), 24);
        }

        #[tokio::test]
        async fn forward_srt_packets_stops_on_write_timeout_and_releases_permit_while_publisher_active()
         {
            let semaphore = Arc::new(Semaphore::new(1));
            let permit = semaphore.clone().acquire_owned().await.unwrap();
            let metrics = Arc::new(crate::metrics::Metrics::default());
            let (tx, rx) = mpsc::channel(8);
            let reads = Arc::new(AtomicUsize::new(0));
            let mut stream = CountingStream {
                rx,
                reads: Arc::clone(&reads),
            };
            let mut sink = StallAfterWritesSink { remaining_ok: 2 };

            let publisher = tokio::spawn(async move {
                loop {
                    if tx
                        .send(Ok((Instant::now(), Bytes::from_static(b"12345678"))))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            });

            let metrics_for_task = Arc::clone(&metrics);
            let session = tokio::spawn(async move {
                let _permit = permit;
                forward_srt_packets(
                    &mut stream,
                    &mut sink,
                    &metrics_for_task,
                    Duration::from_millis(40),
                )
                .await
            });

            let reacquired =
                tokio::time::timeout(Duration::from_secs(1), semaphore.clone().acquire_owned())
                    .await
                    .expect("permit must be released promptly after write timeout")
                    .expect("semaphore open");
            drop(reacquired);

            let total_bytes = session.await.unwrap();
            publisher.abort();
            let _ = publisher.await;

            assert_eq!(
                reads.load(Ordering::SeqCst),
                3,
                "no excess reads after timed-out write"
            );
            assert_eq!(total_bytes, 16);
            assert_eq!(metrics.current_ingest_bytes(), 16);
        }

        #[tokio::test]
        async fn forward_srt_packets_preserves_order_and_backpressure_for_healthy_session() {
            let metrics = Arc::new(crate::metrics::Metrics::default());
            let (tx, rx) = mpsc::channel(8);
            let reads = Arc::new(AtomicUsize::new(0));
            let mut stream = CountingStream {
                rx,
                reads: Arc::clone(&reads),
            };
            let gate = Arc::new(AtomicBool::new(false));
            let waker = Arc::new(parking_lot::Mutex::new(None::<Waker>));
            let mut sink = GatedSink {
                gate: Arc::clone(&gate),
                waker: Arc::clone(&waker),
                received: Vec::new(),
            };

            let packets = [
                Bytes::from_static(b"alpha-01|"),
                Bytes::from_static(b"bravo-02|"),
                Bytes::from_static(b"charlie-03|"),
                Bytes::from_static(b"delta-04|"),
            ];
            for pkt in &packets {
                tx.send(Ok((Instant::now(), pkt.clone()))).await.unwrap();
            }
            drop(tx);

            let metrics_for_task = Arc::clone(&metrics);
            let session = tokio::spawn(async move {
                let total = forward_srt_packets(
                    &mut stream,
                    &mut sink,
                    &metrics_for_task,
                    Duration::from_secs(5),
                )
                .await;
                (total, sink.received)
            });

            // Let the forwarding task poll the first packet and block on the gated sink.
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert_eq!(
                reads.load(Ordering::SeqCst),
                1,
                "backpressure must prevent reading ahead while a write is pending"
            );

            // Release the gate and wake the sink.
            gate.store(true, Ordering::SeqCst);
            if let Some(w) = waker.lock().take() {
                w.wake();
            }

            let (total_bytes, received) = session.await.unwrap();
            let expected: Vec<u8> = packets.iter().flat_map(|p| p.iter().copied()).collect();
            assert_eq!(received, expected);
            assert_eq!(total_bytes, expected.len() as u64);
            assert_eq!(metrics.current_ingest_bytes(), expected.len() as u64);
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn bridge_srt_to_child_cleans_up_and_releases_permit_on_closed_stdin() {
            let mut child = tokio::process::Command::new("true")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .expect("spawn immediate-exit child");

            // Wait until the child exits so writing to its stdin produces BrokenPipe.
            while child.try_wait().unwrap().is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }

            let semaphore = Arc::new(Semaphore::new(1));
            let permit = semaphore.clone().acquire_owned().await.unwrap();
            let metrics = Arc::new(crate::metrics::Metrics::default());
            let (tx, rx) = mpsc::channel(8);
            let reads = Arc::new(AtomicUsize::new(0));
            let stream = CountingStream {
                rx,
                reads: Arc::clone(&reads),
            };

            let publisher = tokio::spawn(async move {
                let payload = Bytes::from(vec![0x47_u8; 1_316]);
                loop {
                    if tx
                        .send(Ok((Instant::now(), payload.clone())))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            });

            let client_ip: SocketAddr = "127.0.0.1:40000".parse().unwrap();
            let session = tokio::spawn(async move {
                let _permit = permit;
                bridge_srt_to_child(
                    stream,
                    child,
                    [String::new(), String::new()],
                    client_ip,
                    metrics,
                    Duration::from_secs(5),
                    Duration::from_millis(50),
                )
                .await;
            });

            let reacquired =
                tokio::time::timeout(Duration::from_secs(2), semaphore.clone().acquire_owned())
                    .await
                    .expect("bridge task must clean up child and release permit on closed stdin")
                    .expect("semaphore open");
            drop(reacquired);

            session.await.unwrap();
            publisher.abort();
            let _ = publisher.await;
            assert_eq!(reads.load(Ordering::SeqCst), 1);
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn bridge_srt_to_child_kills_stalled_child_and_releases_permit_on_write_timeout() {
            let child = tokio::process::Command::new("sleep")
                .arg("60")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .expect("spawn stalled child");

            let semaphore = Arc::new(Semaphore::new(1));
            let permit = semaphore.clone().acquire_owned().await.unwrap();
            let metrics = Arc::new(crate::metrics::Metrics::default());
            let (tx, rx) = mpsc::channel(4);
            let reads = Arc::new(AtomicUsize::new(0));
            let stream = CountingStream {
                rx,
                reads: Arc::clone(&reads),
            };

            let publisher = tokio::spawn(async move {
                // Large chunks fill the OS pipe buffer quickly so stdin.write_all stalls.
                let payload = Bytes::from(vec![0x47_u8; 64 * 1024]);
                loop {
                    if tx
                        .send(Ok((Instant::now(), payload.clone())))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });

            let client_ip: SocketAddr = "127.0.0.1:40001".parse().unwrap();
            let session = tokio::spawn(async move {
                let _permit = permit;
                bridge_srt_to_child(
                    stream,
                    child,
                    [String::new(), String::new()],
                    client_ip,
                    metrics,
                    Duration::from_millis(50),
                    Duration::from_millis(25),
                )
                .await;
            });

            let reacquired =
                tokio::time::timeout(Duration::from_secs(2), semaphore.clone().acquire_owned())
                    .await
                    .expect("bridge task must kill stalled child and release permit on timeout")
                    .expect("semaphore open");
            drop(reacquired);

            session.await.unwrap();
            publisher.abort();
            let _ = publisher.await;
        }
    }

    mod admission_tests {
        use super::*;
        use crate::config::MAX_TARGET_COUNT;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::UdpSocket;
        use tokio::sync::Notify;

        async fn bind_test_listener() -> (SocketAddr, SrtListener, SrtIncoming) {
            let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let local_addr = udp.local_addr().unwrap();
            let (listener, incoming) = SrtListener::builder()
                .latency(Duration::from_millis(20))
                .socket(udp)
                .bind(local_addr)
                .await
                .unwrap();
            (local_addr, listener, incoming)
        }

        #[tokio::test]
        async fn srt_admission_rejects_promptly_at_capacity_and_recovers_when_slot_released() {
            let (local_addr, _listener, incoming) = bind_test_listener().await;
            let slots = Arc::new(Semaphore::new(MAX_TARGET_COUNT));
            let mut held_permits: Vec<OwnedSemaphorePermit> = (0..MAX_TARGET_COUNT)
                .map(|_| slots.clone().try_acquire_owned().unwrap())
                .collect();

            let sessions_started = Arc::new(AtomicUsize::new(0));
            let release_session = Arc::new(Notify::new());
            let session_entered = Arc::new(Notify::new());

            let started_for_task = Arc::clone(&sessions_started);
            let release_for_task = Arc::clone(&release_session);
            let entered_for_task = Arc::clone(&session_entered);

            let server_task = tokio::spawn(serve_srt_incoming(
                incoming,
                Arc::clone(&slots),
                || "secret-key".to_owned(),
                move |socket, _stream_key, _client_ip, slot| {
                    let started = Arc::clone(&started_for_task);
                    let release = Arc::clone(&release_for_task);
                    let entered = Arc::clone(&entered_for_task);
                    async move {
                        let _slot = slot;
                        started.fetch_add(1, Ordering::SeqCst);
                        entered.notify_waiters();
                        release.notified().await;
                        drop(socket);
                    }
                },
            ));

            // Every valid connection under saturation must receive a prompt rejection
            // without stalling the listener or leaving sockets waiting without a bridge.
            for _ in 0..5 {
                let result = tokio::time::timeout(
                    Duration::from_millis(500),
                    SrtSocket::builder().call(local_addr, Some("secret-key")),
                )
                .await
                .expect("SRT listener must reject promptly when FFmpeg capacity is exhausted");
                assert!(
                    result.is_err(),
                    "connection must be rejected while all FFmpeg slots are held"
                );
            }
            assert_eq!(sessions_started.load(Ordering::SeqCst), 0);
            assert_eq!(slots.available_permits(), 0);

            // Release one permit and verify the next eligible connection uses it.
            drop(held_permits.pop());
            assert_eq!(slots.available_permits(), 1);

            let client = tokio::time::timeout(
                Duration::from_millis(500),
                SrtSocket::builder().call(local_addr, Some("secret-key")),
            )
            .await
            .expect("SRT listener must accept promptly once capacity returns")
            .expect("eligible connection should succeed after slot release");

            if sessions_started.load(Ordering::SeqCst) == 0 {
                tokio::time::timeout(Duration::from_millis(500), session_entered.notified())
                    .await
                    .expect("accepted connection must start its bridge session");
            }
            assert_eq!(sessions_started.load(Ordering::SeqCst), 1);
            assert_eq!(slots.available_permits(), 0);

            // While the recovered session holds that slot, another connection is rejected.
            let saturated_again = tokio::time::timeout(
                Duration::from_millis(500),
                SrtSocket::builder().call(local_addr, Some("secret-key")),
            )
            .await
            .expect("listener must remain responsive while recovered session holds the slot");
            assert!(saturated_again.is_err());

            // End the session and confirm the slot is released back to the semaphore.
            release_session.notify_waiters();
            drop(client);

            let reacquired =
                tokio::time::timeout(Duration::from_millis(500), slots.clone().acquire_owned())
                    .await
                    .expect("slot must be released when SRT session finishes")
                    .unwrap();
            drop(reacquired);

            server_task.abort();
            let _ = server_task.await;
        }

        #[tokio::test]
        async fn srt_admission_preserves_authentication_under_available_and_exhausted_capacity() {
            let (local_addr, _listener, incoming) = bind_test_listener().await;
            let slots = Arc::new(Semaphore::new(1));
            let sessions_started = Arc::new(AtomicUsize::new(0));
            let started_for_task = Arc::clone(&sessions_started);

            let server_task = tokio::spawn(serve_srt_incoming(
                incoming,
                Arc::clone(&slots),
                || "expected-key".to_owned(),
                move |socket, _stream_key, _client_ip, slot| {
                    let started = Arc::clone(&started_for_task);
                    async move {
                        let _slot = slot;
                        started.fetch_add(1, Ordering::SeqCst);
                        drop(socket);
                    }
                },
            ));

            // Invalid key with capacity available must be rejected and must not leak a slot.
            let invalid = tokio::time::timeout(
                Duration::from_millis(500),
                SrtSocket::builder().call(local_addr, Some("wrong-key")),
            )
            .await
            .expect("invalid key rejection should be prompt");
            assert!(invalid.is_err());
            assert_eq!(slots.available_permits(), 1);
            assert_eq!(sessions_started.load(Ordering::SeqCst), 0);

            // Invalid key when capacity is exhausted must also be rejected promptly.
            let held = slots.clone().try_acquire_owned().unwrap();
            let invalid_at_capacity = tokio::time::timeout(
                Duration::from_millis(500),
                SrtSocket::builder().call(local_addr, Some("wrong-key")),
            )
            .await
            .expect("invalid key at capacity should still be rejected promptly");
            assert!(invalid_at_capacity.is_err());
            assert_eq!(sessions_started.load(Ordering::SeqCst), 0);
            drop(held);

            // Valid key with capacity available succeeds.
            let valid = tokio::time::timeout(
                Duration::from_millis(500),
                SrtSocket::builder().call(local_addr, Some("expected-key")),
            )
            .await
            .expect("valid key with available capacity should succeed")
            .expect("valid connection accepted");
            drop(valid);

            server_task.abort();
            let _ = server_task.await;
        }

        #[tokio::test]
        async fn srt_admission_releases_reserved_slot_on_handshake_failure() {
            let (local_addr, mut listener, mut incoming) = bind_test_listener().await;
            let slots = Arc::new(Semaphore::new(2));
            let sessions_started = Arc::new(AtomicUsize::new(0));

            let client_task = tokio::spawn(async move {
                let _ = SrtSocket::builder()
                    .call(local_addr, Some("secret-key"))
                    .await;
            });

            let request =
                tokio::time::timeout(Duration::from_millis(500), incoming.incoming().next())
                    .await
                    .expect("listener should receive incoming SRT request")
                    .expect("incoming stream open");

            // Close the listener before admitting so `request.accept(None)` fails
            // with a handshake/transport error after reserving a slot.
            listener.close().await;
            drop(incoming);

            let started_for_closure = Arc::clone(&sessions_started);
            let mut on_session =
                move |socket: SrtSocket,
                      _stream_key: String,
                      _client_ip: SocketAddr,
                      slot: OwnedSemaphorePermit| {
                    let started = Arc::clone(&started_for_closure);
                    async move {
                        let _slot = slot;
                        started.fetch_add(1, Ordering::SeqCst);
                        drop(socket);
                    }
                };

            admit_srt_request(request, &slots, "secret-key", &mut on_session).await;

            assert_eq!(
                slots.available_permits(),
                2,
                "reserved FFmpeg slot must be released when handshake confirmation fails"
            );
            assert_eq!(sessions_started.load(Ordering::SeqCst), 0);

            client_task.abort();
            let _ = client_task.await;
        }

        #[tokio::test]
        async fn srt_admission_shares_process_ffmpeg_slots_with_relays() {
            let (local_addr, _listener, incoming) = bind_test_listener().await;
            let shared_slots = Arc::clone(&crate::server::relay::FFMPEG_SLOTS);

            // Drain all currently available process-wide FFmpeg slots to simulate
            // relays / direct tests saturating the shared limiter.
            let mut held_permits = Vec::new();
            while let Ok(permit) = shared_slots.clone().try_acquire_owned() {
                held_permits.push(permit);
            }

            let server_task = tokio::spawn(serve_srt_incoming(
                incoming,
                Arc::clone(&shared_slots),
                || "shared-slot-key".to_owned(),
                |socket, _stream_key, _client_ip, slot| async move {
                    let _slot = slot;
                    drop(socket);
                },
            ));

            let rejected = tokio::time::timeout(
                Duration::from_millis(500),
                SrtSocket::builder().call(local_addr, Some("shared-slot-key")),
            )
            .await
            .expect("SRT listener must reject promptly when shared FFMPEG_SLOTS is exhausted");
            assert!(rejected.is_err());

            // Release one shared slot and confirm SRT ingest can immediately use it.
            let released_one = held_permits.pop();
            assert!(
                released_one.is_some(),
                "expected at least one permit in shared FFMPEG_SLOTS"
            );
            drop(released_one);

            let accepted = tokio::time::timeout(
                Duration::from_millis(500),
                SrtSocket::builder().call(local_addr, Some("shared-slot-key")),
            )
            .await
            .expect("SRT listener must accept once a shared FFMPEG_SLOTS permit is freed")
            .expect("connection should succeed using shared FFMPEG_SLOTS permit");
            drop(accepted);

            server_task.abort();
            let _ = server_task.await;
            drop(held_permits);
        }
    }
}
