use crate::config::{MAX_TARGET_COUNT, MAX_TEST_STREAM_DURATION_SECS, TargetConfig};
use crate::metrics::{Metrics, TargetBitrate};
use crate::telemetry::Telemetry;
use crate::util::redact_secrets;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::JoinHandle;

const MAX_CONCURRENT_FFMPEG_PROCESSES: usize = MAX_TARGET_COUNT;
const RELAY_CANCEL_TIMEOUT: Duration = Duration::from_secs(5);
// Deployment-level CPU and memory cgroup limits remain a follow-up under GOAL-302.
pub(crate) static FFMPEG_SLOTS: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(MAX_CONCURRENT_FFMPEG_PROCESSES)));

pub struct RelayProcess {
    pub cancel: watch::Sender<bool>,
    pub task: JoinHandle<()>,
}

pub fn spawn_relay(
    metrics: Arc<Metrics>,
    telemetry: Arc<Telemetry>,
    source_url: String,
    target: TargetConfig,
) -> RelayProcess {
    let (cancel, cancel_rx) = watch::channel(false);
    let task = tokio::spawn(supervise_relay(
        metrics, telemetry, source_url, target, cancel_rx,
    ));
    RelayProcess { cancel, task }
}

pub async fn cancel_relays(relays: Vec<RelayProcess>) {
    cancel_relays_with_timeout(relays, RELAY_CANCEL_TIMEOUT).await;
}

pub(crate) async fn cancel_relays_with_timeout(relays: Vec<RelayProcess>, timeout: Duration) {
    if relays.is_empty() {
        return;
    }

    // Signal every supervisor before awaiting any of them so cleanup runs concurrently.
    let mut tasks: Vec<Option<JoinHandle<()>>> = relays
        .into_iter()
        .map(|relay| {
            let _ = relay.cancel.send(true);
            Some(relay.task)
        })
        .collect();

    let join_all_pending = std::future::poll_fn(|cx| {
        let mut any_pending = false;
        for slot in &mut tasks {
            if let Some(handle) = slot.as_mut() {
                match std::pin::Pin::new(handle).poll(cx) {
                    std::task::Poll::Ready(result) => {
                        *slot = None;
                        if let Err(join_error) = result {
                            tracing::warn!(
                                %join_error,
                                "Relay task ended with join error during cancel"
                            );
                        }
                    }
                    std::task::Poll::Pending => {
                        any_pending = true;
                    }
                }
            }
        }
        if any_pending {
            std::task::Poll::Pending
        } else {
            std::task::Poll::Ready(())
        }
    });

    if tokio::time::timeout(timeout, join_all_pending)
        .await
        .is_err()
    {
        let mut timed_out = Vec::new();
        for handle in tasks.into_iter().flatten() {
            handle.abort();
            timed_out.push(handle);
        }
        tracing::warn!(
            count = timed_out.len(),
            timeout_ms = timeout.as_millis() as u64,
            "Relay task(s) did not stop within shared cancel deadline; aborting"
        );
        for handle in timed_out {
            match handle.await {
                Ok(()) => {}
                Err(join_error) if join_error.is_cancelled() => {}
                Err(join_error) => {
                    tracing::warn!(%join_error, "Aborted relay task ended with join error");
                }
            }
        }
    }
}

pub fn target_destination(target: &TargetConfig) -> String {
    let key = target.stream_key.trim();
    if key.is_empty() {
        target.url.trim().to_string()
    } else if target.url.ends_with('/') {
        format!("{}{}", target.url.trim_end(), key)
    } else {
        format!("{}/{}", target.url.trim_end_matches('/'), key)
    }
}

pub fn run_direct_test(
    metrics: Arc<Metrics>,
    running: Arc<AtomicBool>,
    duration_secs: u64,
    targets: Vec<TargetConfig>,
) -> bool {
    if duration_secs == 0
        || duration_secs > MAX_TEST_STREAM_DURATION_SECS
        || targets.is_empty()
        || targets.len() > MAX_TARGET_COUNT
    {
        tracing::warn!(
            duration_secs,
            target_count = targets.len(),
            "Rejected direct test stream outside configured resource limits"
        );
        return false;
    }
    if running.swap(true, Ordering::SeqCst) {
        tracing::warn!("Direct test stream is already in progress; ignoring duplicate request");
        return false;
    }

    tokio::spawn(async move {
        struct RunningGuard(Arc<AtomicBool>);
        impl Drop for RunningGuard {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        let _guard = RunningGuard(running);

        tracing::info!(
            duration_secs,
            target_count = targets.len(),
            "Starting direct test stream to enabled targets"
        );
        let mut tasks = tokio::task::JoinSet::new();
        for target in targets {
            let metrics = Arc::clone(&metrics);
            tasks.spawn(async move {
                let _ffmpeg_slot = match FFMPEG_SLOTS.clone().acquire_owned().await {
                    Ok(slot) => slot,
                    Err(error) => {
                        tracing::error!(%error, "FFmpeg process limiter closed");
                        return;
                    }
                };
                let bitrate = metrics.register_target(target.name.clone());
                let destination = target_destination(&target);
                let secrets = [destination.clone(), target.stream_key.clone()];
                let video_source =
                    format!("testsrc=duration={duration_secs}:size=1280x720:rate=30");
                let audio_source = format!("sine=frequency=1000:duration={duration_secs}");
                let child = tokio::process::Command::new("ffmpeg")
                    .args([
                        "-hide_banner",
                        "-loglevel",
                        "warning",
                        "-stats_period",
                        "1",
                        "-progress",
                        "pipe:1",
                        "-re",
                        "-f",
                        "lavfi",
                        "-i",
                        &video_source,
                        "-f",
                        "lavfi",
                        "-i",
                        &audio_source,
                        "-c:v",
                        "libx264",
                        "-preset",
                        "veryfast",
                        "-pix_fmt",
                        "yuv420p",
                        "-g",
                        "60",
                        "-keyint_min",
                        "60",
                        "-sc_threshold",
                        "0",
                        "-c:a",
                        "aac",
                        "-b:a",
                        "128k",
                        "-f",
                        "flv",
                        &destination,
                    ])
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true)
                    .spawn();

                let mut child = match child {
                    Ok(child) => child,
                    Err(error) => {
                        bitrate.update_from_ffmpeg(0);
                        metrics.unregister_target(&target.name);
                        tracing::error!(
                            name = %target.name,
                            %error,
                            "Direct target test FFmpeg failed to start"
                        );
                        return;
                    }
                };

                tracing::info!(
                    name = %target.name,
                    duration_secs,
                    "Direct target test stream process started"
                );

                let stdout_task = child.stdout.take().map(|stdout| {
                    let bitrate = Arc::clone(&bitrate);
                    let target_name = target.name.clone();
                    tokio::spawn(async move {
                        let mut lines = BufReader::new(stdout).lines();
                        let mut current_bitrate_bps = 0_u64;
                        let mut current_total_bytes = 0_u64;
                        let mut current_speed = String::new();
                        let mut last_progress_log = tokio::time::Instant::now();

                        loop {
                            match lines.next_line().await {
                                Ok(Some(line)) => {
                                    if let Some(value) = line.strip_prefix("bitrate=") {
                                        if let Some(bps) = parse_ffmpeg_bitrate(value) {
                                            current_bitrate_bps = bps;
                                            bitrate.update_from_ffmpeg(bps);
                                        }
                                    } else if let Some(value) = line.strip_prefix("total_size=") {
                                        if let Some(bytes) = parse_ffmpeg_total_size(value) {
                                            current_total_bytes = bytes;
                                        }
                                    } else if let Some(value) = line.strip_prefix("speed=") {
                                        current_speed = value.trim().to_string();
                                    } else if let Some(value) = line.strip_prefix("progress=") {
                                        let progress = value.trim();
                                        if progress == "continue"
                                            && last_progress_log.elapsed() >= Duration::from_secs(3)
                                        {
                                            tracing::info!(
                                                name = %target_name,
                                                bitrate = %format_bitrate_display(current_bitrate_bps),
                                                sent = %format_bytes_display(current_total_bytes),
                                                speed = %current_speed,
                                                "Direct test stream progress"
                                            );
                                            last_progress_log = tokio::time::Instant::now();
                                        }
                                    }
                                }
                                Ok(None) => break,
                                Err(error) => {
                                    tracing::warn!(name = %target_name, %error, "Direct test stdout read error");
                                    break;
                                }
                            }
                        }
                        current_total_bytes
                    })
                });

                let stderr_task = child.stderr.take().map(|stderr| {
                    let target_name = target.name.clone();
                    let secrets = secrets.clone();
                    tokio::spawn(async move {
                        let mut lines = BufReader::new(stderr).lines();
                        // Ring buffer: keep only the tail for failure diagnostics.
                        let mut captured_stderr: std::collections::VecDeque<String> =
                            std::collections::VecDeque::with_capacity(50);
                        loop {
                            match lines.next_line().await {
                                Ok(Some(line)) => {
                                    let detail = redact_secrets(&line, &secrets);
                                    let trimmed = detail.trim();
                                    if !trimmed.is_empty() {
                                        tracing::warn!(
                                            name = %target_name,
                                            detail = %trimmed,
                                            "Direct test FFmpeg diagnostic"
                                        );
                                        if captured_stderr.len() >= 50 {
                                            captured_stderr.pop_front();
                                        }
                                        captured_stderr.push_back(trimmed.to_string());
                                    }
                                }
                                Ok(None) => break,
                                Err(error) => {
                                    tracing::warn!(name = %target_name, %error, "Direct test stderr read error");
                                    break;
                                }
                            }
                        }
                        captured_stderr.into_iter().collect::<Vec<_>>().join("\n")
                    })
                });

                enum DirectTestOutcome {
                    Succeeded,
                    Failed(std::process::ExitStatus),
                    WaitError(std::io::Error),
                    TimedOut,
                }

                let process_timeout = direct_test_timeout(duration_secs);
                let outcome = match tokio::time::timeout(process_timeout, child.wait()).await {
                    Ok(Ok(status)) if status.success() => DirectTestOutcome::Succeeded,
                    Ok(Ok(status)) => DirectTestOutcome::Failed(status),
                    Ok(Err(error)) => DirectTestOutcome::WaitError(error),
                    Err(_) => {
                        tracing::error!(
                            name = %target.name,
                            timeout_secs = process_timeout.as_secs(),
                            "Direct target test timed out; terminating FFmpeg"
                        );
                        let _ = child.start_kill();
                        // Bound the second wait so a hung ffmpeg can't hold the slot forever.
                        if tokio::time::timeout(Duration::from_secs(5), child.wait())
                            .await
                            .is_err()
                        {
                            let _ = child.kill().await;
                            let _ = child.wait().await;
                        }
                        DirectTestOutcome::TimedOut
                    }
                };
                bitrate.update_from_ffmpeg(0);
                metrics.unregister_target(&target.name);

                let total_bytes = if let Some(task) = stdout_task {
                    match task.await {
                        Ok(bytes) => bytes,
                        Err(join_error) => {
                            tracing::warn!(name = %target.name, %join_error, "Direct test stdout task failed");
                            0
                        }
                    }
                } else {
                    0
                };

                let captured_stderr = if let Some(task) = stderr_task {
                    match task.await {
                        Ok(output) => output,
                        Err(join_error) => {
                            tracing::warn!(name = %target.name, %join_error, "Direct test stderr task failed");
                            String::new()
                        }
                    }
                } else {
                    String::new()
                };

                if total_bytes > 0 {
                    metrics.add_egress_bytes(total_bytes);
                }

                match outcome {
                    DirectTestOutcome::TimedOut => {}
                    DirectTestOutcome::Succeeded => {
                        if total_bytes > 0 {
                            tracing::info!(
                                name = %target.name,
                                total_sent = %format_bytes_display(total_bytes),
                                "Direct target test completed successfully"
                            );
                        } else {
                            tracing::info!(
                                name = %target.name,
                                "Direct target test completed successfully"
                            );
                        }
                    }
                    DirectTestOutcome::Failed(status) => {
                        let detail = safe_ffmpeg_failure(
                            &captured_stderr,
                            &[target.stream_key.clone(), destination],
                        );
                        tracing::error!(
                            name = %target.name,
                            %status,
                            %detail,
                            "Direct target test failed"
                        );
                    }
                    DirectTestOutcome::WaitError(error) => {
                        tracing::error!(
                            name = %target.name,
                            %error,
                            "Failed while waiting for direct target test FFmpeg"
                        );
                    }
                }
            });
        }
        while let Some(result) = tasks.join_next().await {
            if let Err(error) = result {
                tracing::error!(%error, "Direct target test task failed");
            }
        }
        tracing::info!("Direct test stream completed for all targets");
    });
    true
}

fn direct_test_timeout(duration_secs: u64) -> Duration {
    Duration::from_secs(duration_secs.saturating_add(15))
}

struct AbortOnDrop(JoinHandle<()>);

impl AbortOnDrop {
    async fn abort_and_join(mut self) {
        self.0.abort();
        let _ = (&mut self.0).await;
    }

    async fn join(mut self) -> Result<(), tokio::task::JoinError> {
        (&mut self.0).await
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct TargetRegistrationGuard {
    metrics: Arc<Metrics>,
    target_name: String,
    bitrate: Arc<TargetBitrate>,
}

impl TargetRegistrationGuard {
    fn new(metrics: Arc<Metrics>, target_name: String) -> Self {
        let bitrate = metrics.register_target(target_name.clone());
        Self {
            metrics,
            target_name,
            bitrate,
        }
    }

    fn bitrate(&self) -> &Arc<TargetBitrate> {
        &self.bitrate
    }
}

impl Drop for TargetRegistrationGuard {
    fn drop(&mut self) {
        self.bitrate.update_from_ffmpeg(0);
        self.metrics.unregister_target(&self.target_name);
    }
}

async fn wait_for_cancel(cancel: &mut watch::Receiver<bool>) {
    let _ = cancel.wait_for(|&cancelled| cancelled).await;
}

async fn acquire_ffmpeg_slot(
    slots: &Arc<Semaphore>,
    cancel: &mut watch::Receiver<bool>,
) -> Option<OwnedSemaphorePermit> {
    if *cancel.borrow() {
        return None;
    }
    tokio::select! {
        biased;
        _ = wait_for_cancel(cancel) => None,
        permit = Arc::clone(slots).acquire_owned() => match permit {
            Ok(slot) => {
                if *cancel.borrow() {
                    drop(slot);
                    None
                } else {
                    Some(slot)
                }
            }
            Err(error) => {
                tracing::error!(%error, "FFmpeg process limiter closed");
                None
            }
        }
    }
}

fn spawn_ffmpeg_relay(
    source_url: &str,
    destination: &str,
) -> std::io::Result<tokio::process::Child> {
    tokio::process::Command::new("ffmpeg")
        .args([
            "-loglevel",
            "warning",
            "-stats_period",
            "1",
            "-progress",
            "pipe:1",
            "-i",
            source_url,
            "-c",
            "copy",
            "-f",
            "flv",
            destination,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
}

async fn supervise_relay(
    metrics: Arc<Metrics>,
    telemetry: Arc<Telemetry>,
    source_url: String,
    target: TargetConfig,
    cancel: watch::Receiver<bool>,
) {
    supervise_relay_with(
        metrics,
        telemetry,
        source_url,
        target,
        cancel,
        Arc::clone(&FFMPEG_SLOTS),
        spawn_ffmpeg_relay,
    )
    .await;
}

async fn supervise_relay_with<F>(
    metrics: Arc<Metrics>,
    telemetry: Arc<Telemetry>,
    source_url: String,
    target: TargetConfig,
    mut cancel: watch::Receiver<bool>,
    slots: Arc<Semaphore>,
    mut spawn_child: F,
) where
    F: FnMut(&str, &str) -> std::io::Result<tokio::process::Child>,
{
    let target_guard = TargetRegistrationGuard::new(Arc::clone(&metrics), target.name.clone());
    let bitrate = Arc::clone(target_guard.bitrate());
    let destination = target_destination(&target);
    let secrets = [
        source_url.clone(),
        destination.clone(),
        target.stream_key.clone(),
    ];
    let mut retry_seconds = 1_u64;
    let mut attempt = 0_u64;

    loop {
        if *cancel.borrow() {
            break;
        }
        attempt = attempt.saturating_add(1);
        let Some(ffmpeg_slot) = acquire_ffmpeg_slot(&slots, &mut cancel).await else {
            break;
        };
        let started_at = tokio::time::Instant::now();
        let child = spawn_child(&source_url, &destination);

        let mut child = match child {
            Ok(child) => child,
            Err(error) => {
                drop(ffmpeg_slot);
                telemetry.record_relay_failure();
                tracing::error!(name = %target.name, attempt, %error, "Failed to start target relay FFmpeg");
                if wait_for_retry(&mut cancel, retry_seconds).await {
                    break;
                }
                retry_seconds = (retry_seconds * 2).min(30);
                continue;
            }
        };
        tracing::info!(name = %target.name, attempt, "Stream target relay process started");

        let stdout_task = child.stdout.take().map(|stdout| {
            let bitrate = Arc::clone(&bitrate);
            let metrics = Arc::clone(&metrics);
            AbortOnDrop(tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                loop {
                    match lines.next_line().await {
                        Ok(Some(line)) => {
                            if let Some(value) = line.strip_prefix("bitrate=")
                                && let Some(bps) = parse_ffmpeg_bitrate(value)
                            {
                                bitrate.update_from_ffmpeg(bps);
                            } else if let Some(value) = line.strip_prefix("total_size=")
                                && let Some(total) = parse_ffmpeg_total_size(value)
                            {
                                let delta = bitrate.update_total_bytes(total);
                                if delta > 0 {
                                    metrics.add_egress_bytes(delta);
                                }
                            }
                        }
                        Ok(None) => break,
                        Err(error) => {
                            tracing::warn!(%error, "Relay FFmpeg stdout read error; stopping bitrate drain");
                            break;
                        }
                    }
                }
            }))
        });
        let stderr_task = child.stderr.take().map(|stderr| {
            let target_name = target.name.clone();
            let secrets = secrets.clone();
            AbortOnDrop(tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                loop {
                    match lines.next_line().await {
                        Ok(Some(line)) => {
                            let detail = redact_secrets(&line, &secrets);
                            if !detail.trim().is_empty() {
                                tracing::warn!(name = %target_name, %detail, "Relay FFmpeg diagnostic");
                            }
                        }
                        Ok(None) => break,
                        Err(error) => {
                            tracing::warn!(name = %target_name, %error, "Relay FFmpeg stderr read error");
                            break;
                        }
                    }
                }
            }))
        });

        enum RelayRunOutcome {
            Cancelled,
            Exited(std::io::Result<std::process::ExitStatus>),
        }

        let outcome = tokio::select! {
            biased;
            _ = wait_for_cancel(&mut cancel) => {
                let _ = child.start_kill();
                // Bound the wait so a hung ffmpeg can't hold the slot forever.
                let _ = tokio::time::timeout(RELAY_CANCEL_TIMEOUT, child.wait()).await;
                RelayRunOutcome::Cancelled
            }
            result = child.wait() => RelayRunOutcome::Exited(result),
        };
        bitrate.update_from_ffmpeg(0);

        let exit = match outcome {
            RelayRunOutcome::Cancelled => {
                if let Some(task) = stdout_task {
                    task.abort_and_join().await;
                }
                if let Some(task) = stderr_task {
                    task.abort_and_join().await;
                }
                drop(ffmpeg_slot);
                break;
            }
            RelayRunOutcome::Exited(exit) => {
                if let Some(task) = stdout_task
                    && let Err(join_error) = task.join().await
                {
                    tracing::warn!(name = %target.name, %join_error, "Relay stdout drain task failed");
                }
                if let Some(task) = stderr_task
                    && let Err(join_error) = task.join().await
                {
                    tracing::warn!(name = %target.name, %join_error, "Relay stderr drain task failed");
                }
                // Release the ffmpeg slot before the reconnect backoff sleep.
                drop(ffmpeg_slot);
                exit
            }
        };
        telemetry.record_relay_failure();
        match exit {
            Ok(status) if status.success() => {
                tracing::warn!(name = %target.name, %status, "Stream target relay exited")
            }
            Ok(status) => {
                tracing::warn!(name = %target.name, %status, "Stream target relay disconnected")
            }
            Err(error) => {
                tracing::error!(name = %target.name, %error, "Failed while waiting for target relay")
            }
        }
        if started_at.elapsed() >= Duration::from_secs(30) {
            retry_seconds = 1;
        }
        tracing::warn!(name = %target.name, retry_seconds, "Target relay will reconnect");
        if wait_for_retry(&mut cancel, retry_seconds).await {
            break;
        }
        retry_seconds = (retry_seconds * 2).min(30);
    }

    drop(target_guard);
    tracing::info!(name = %target.name, "Stream target relay supervisor stopped");
}

async fn wait_for_retry(cancel: &mut watch::Receiver<bool>, seconds: u64) -> bool {
    if *cancel.borrow() {
        return true;
    }
    // Add small jitter so multiple targets don't retry in lockstep.
    let jitter = (tokio::time::Instant::now().elapsed().as_nanos() % 500) as u64;
    let backoff = Duration::from_secs(seconds).saturating_add(Duration::from_millis(jitter));
    tokio::select! {
        biased;
        _ = wait_for_cancel(cancel) => true,
        _ = tokio::time::sleep(backoff) => *cancel.borrow(),
    }
}

pub fn parse_ffmpeg_bitrate(value: &str) -> Option<u64> {
    let value = value.trim();
    let number = value.strip_suffix("kbits/s")?.trim().parse::<f64>().ok()?;
    number
        .is_finite()
        .then_some((number.max(0.0) * 1_000.0) as u64)
}

pub fn parse_ffmpeg_total_size(value: &str) -> Option<u64> {
    let value = value.trim();
    if value == "N/A" {
        return None;
    }
    value.parse::<u64>().ok()
}

pub fn format_bytes_display(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{:.2} GB", bytes as f64 / 1_000_000_000.0)
    } else if bytes >= 1_000_000 {
        format!("{:.2} MB", bytes as f64 / 1_000_000.0)
    } else if bytes >= 1_000 {
        format!("{:.1} KB", bytes as f64 / 1_000.0)
    } else {
        format!("{bytes} B")
    }
}

pub fn format_bitrate_display(bits_per_second: u64) -> String {
    if bits_per_second >= 1_000_000 {
        format!("{:.2} Mbps", bits_per_second as f64 / 1_000_000.0)
    } else if bits_per_second >= 1_000 {
        format!("{:.0} Kbps", bits_per_second as f64 / 1_000.0)
    } else {
        format!("{bits_per_second} bps")
    }
}

pub fn safe_ffmpeg_failure(stderr: &str, secrets: &[String]) -> String {
    let detail = stderr.to_ascii_lowercase();
    for (needle, message) in [
        ("connection refused", "Connection refused by target"),
        ("connection timed out", "Connection to target timed out"),
        ("network is unreachable", "Target network is unreachable"),
        (
            "name or service not known",
            "Target hostname could not be resolved",
        ),
        ("authentication", "Target rejected authentication"),
        ("broken pipe", "Target closed the connection"),
        ("server error", "Target returned a server error"),
        ("unknown encoder", "Required FFmpeg encoder is unavailable"),
    ] {
        if detail.contains(needle) {
            return message.to_owned();
        }
    }
    let sanitized = redact_secrets(stderr, secrets)
        .chars()
        .filter(|character| !character.is_control() || matches!(character, '\n' | '\t'))
        .collect::<String>();
    let sanitized = sanitized.trim();
    if sanitized.is_empty() {
        return "FFmpeg exited without diagnostic output".to_owned();
    }
    let desired_start = sanitized.len().saturating_sub(2_000);
    let start = sanitized
        .char_indices()
        .find(|(index, _)| *index >= desired_start)
        .map_or(0, |(index, _)| index);
    sanitized[start..].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ffmpeg_progress_bitrate() {
        assert_eq!(parse_ffmpeg_bitrate(" 2450.5kbits/s"), Some(2_450_500));
        assert_eq!(parse_ffmpeg_bitrate("N/A"), None);
    }

    #[test]
    fn parses_ffmpeg_total_size() {
        assert_eq!(parse_ffmpeg_total_size("46015"), Some(46015));
        assert_eq!(parse_ffmpeg_total_size("  1024  "), Some(1024));
        assert_eq!(parse_ffmpeg_total_size("N/A"), None);
    }

    #[test]
    fn formats_bytes_display() {
        assert_eq!(format_bytes_display(500), "500 B");
        assert_eq!(format_bytes_display(1500), "1.5 KB");
        assert_eq!(format_bytes_display(2_500_000), "2.50 MB");
        assert_eq!(format_bytes_display(3_200_000_000), "3.20 GB");
    }

    #[test]
    fn formats_bitrate_display() {
        assert_eq!(format_bitrate_display(500), "500 bps");
        assert_eq!(format_bitrate_display(500_000), "500 Kbps");
        assert_eq!(format_bitrate_display(2_500_000), "2.50 Mbps");
    }

    #[test]
    fn ffmpeg_failure_summary_does_not_echo_diagnostics() {
        let stderr = "rtmp://example.test/app/private-key: Connection refused";
        let secrets = vec!["private-key".to_owned()];
        assert_eq!(
            safe_ffmpeg_failure(stderr, &secrets),
            "Connection refused by target"
        );
        assert!(!safe_ffmpeg_failure(stderr, &secrets).contains("private-key"));
    }

    #[test]
    fn unknown_ffmpeg_failure_keeps_safe_diagnostic_text() {
        let stderr =
            "rtmp://example.test/app/private-key: Invalid data found when processing input";
        let detail = safe_ffmpeg_failure(stderr, &["private-key".to_owned()]);
        assert_eq!(
            detail,
            "rtmp://example.test/[RTMP_URL_REDACTED]: Invalid data found when processing input"
        );
    }

    #[test]
    fn metrics_target_lifecycle_updates_and_unregisters() {
        let metrics = Metrics::default();
        let target_name = "Twitch".to_string();
        let bitrate = metrics.register_target(target_name.clone());

        assert_eq!(metrics.current_target_bitrates().len(), 1);
        assert_eq!(metrics.current_target_bitrates()[0].name, "Twitch");
        assert_eq!(metrics.current_target_bitrates()[0].outbound_bps, 0);

        bitrate.update_from_ffmpeg(2_500_000);
        assert_eq!(metrics.current_target_bitrates()[0].outbound_bps, 2_500_000);

        bitrate.update_from_ffmpeg(0);
        metrics.unregister_target(&target_name);
        assert!(metrics.current_target_bitrates().is_empty());
    }

    #[test]
    fn direct_test_rejects_resource_exhausting_inputs() {
        let metrics = Arc::new(Metrics::default());
        let running = Arc::new(AtomicBool::new(false));
        let target = TargetConfig {
            id: "test-1".into(),
            name: "test".into(),
            url: "rtmp://192.0.2.10/live".into(),
            stream_key: String::new(),
            public_url: None,
            enabled: true,
            group_id: None,
            platform: Default::default(),
        };

        assert!(!run_direct_test(
            Arc::clone(&metrics),
            Arc::clone(&running),
            MAX_TEST_STREAM_DURATION_SECS + 1,
            vec![target.clone()],
        ));
        assert!(!run_direct_test(
            metrics,
            running,
            15,
            vec![target; MAX_TARGET_COUNT + 1],
        ));
    }

    #[test]
    fn direct_test_timeout_allows_for_connection_and_shutdown() {
        assert_eq!(direct_test_timeout(15), Duration::from_secs(30));
        assert_eq!(direct_test_timeout(u64::MAX), Duration::from_secs(u64::MAX));
    }

    struct ActiveCounterGuard(Arc<std::sync::atomic::AtomicUsize>);

    impl ActiveCounterGuard {
        fn new(counter: &Arc<std::sync::atomic::AtomicUsize>) -> Self {
            counter.fetch_add(1, Ordering::SeqCst);
            Self(Arc::clone(counter))
        }
    }

    impl Drop for ActiveCounterGuard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn cancel_relays_signals_all_supervisors_concurrently() {
        use std::sync::atomic::AtomicUsize;

        let target_count = 10;
        let exit_delay = Duration::from_millis(50);
        let active_workers = Arc::new(AtomicUsize::new(0));
        let signalled_workers = Arc::new(AtomicUsize::new(0));
        let signal_times = Arc::new(parking_lot::Mutex::new(Vec::with_capacity(target_count)));

        let relays: Vec<RelayProcess> = (0..target_count)
            .map(|_| {
                let (cancel, mut cancel_rx) = watch::channel(false);
                let active_workers = Arc::clone(&active_workers);
                let signalled_workers = Arc::clone(&signalled_workers);
                let signal_times = Arc::clone(&signal_times);
                let task = tokio::spawn(async move {
                    let _guard = ActiveCounterGuard::new(&active_workers);
                    wait_for_cancel(&mut cancel_rx).await;
                    signalled_workers.fetch_add(1, Ordering::SeqCst);
                    signal_times.lock().push(tokio::time::Instant::now());
                    tokio::time::sleep(exit_delay).await;
                });
                RelayProcess { cancel, task }
            })
            .collect();

        tokio::task::yield_now().await;

        let started = tokio::time::Instant::now();
        cancel_relays_with_timeout(relays, Duration::from_secs(2)).await;
        let elapsed = started.elapsed();

        assert_eq!(signalled_workers.load(Ordering::SeqCst), target_count);
        assert_eq!(active_workers.load(Ordering::SeqCst), 0);
        assert!(
            elapsed < Duration::from_millis(250),
            "expected concurrent cancellation (~50ms), took {elapsed:?}"
        );

        let times = signal_times.lock();
        assert_eq!(times.len(), target_count);
        let first = times.iter().min().copied().unwrap();
        let last = times.iter().max().copied().unwrap();
        assert!(
            last.saturating_duration_since(first) < Duration::from_millis(40),
            "expected all supervisors to be signalled concurrently, spread was {:?}",
            last.saturating_duration_since(first)
        );
    }

    #[tokio::test]
    async fn cancel_relays_enforces_shared_deadline_and_cleans_up_unresponsive_supervisors() {
        use std::sync::atomic::AtomicUsize;

        let responsive_count = 5;
        let unresponsive_count = 5;
        let shared_deadline = Duration::from_millis(60);

        let metrics = Arc::new(Metrics::default());
        let slots = Arc::new(Semaphore::new(unresponsive_count));
        let active_workers = Arc::new(AtomicUsize::new(0));
        let active_children = Arc::new(AtomicUsize::new(0));

        let mut relays = Vec::with_capacity(responsive_count + unresponsive_count);

        for _ in 0..responsive_count {
            let (cancel, mut cancel_rx) = watch::channel(false);
            let active_workers = Arc::clone(&active_workers);
            let task = tokio::spawn(async move {
                let _guard = ActiveCounterGuard::new(&active_workers);
                wait_for_cancel(&mut cancel_rx).await;
                tokio::time::sleep(Duration::from_millis(15)).await;
            });
            relays.push(RelayProcess { cancel, task });
        }

        for index in 0..unresponsive_count {
            let (cancel, _cancel_rx) = watch::channel(false);
            let metrics = Arc::clone(&metrics);
            let slots = Arc::clone(&slots);
            let active_workers = Arc::clone(&active_workers);
            let active_children = Arc::clone(&active_children);
            let target_name = format!("unresponsive-{index}");
            let task = tokio::spawn(async move {
                let _worker_guard = ActiveCounterGuard::new(&active_workers);
                let _target_guard = TargetRegistrationGuard::new(metrics, target_name);
                let _slot = slots.acquire_owned().await.expect("acquire test slot");
                let _child_task = AbortOnDrop(tokio::spawn(async move {
                    let _child_guard = ActiveCounterGuard::new(&active_children);
                    std::future::pending::<()>().await;
                }));
                std::future::pending::<()>().await;
            });
            relays.push(RelayProcess { cancel, task });
        }

        // Wait until all unresponsive supervisors have acquired slots, registered targets, and spawned children.
        let ready_deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while tokio::time::Instant::now() < ready_deadline {
            if slots.available_permits() == 0
                && metrics.current_target_bitrates().len() == unresponsive_count
                && active_children.load(Ordering::SeqCst) == unresponsive_count
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(slots.available_permits(), 0);
        assert_eq!(metrics.current_target_bitrates().len(), unresponsive_count);
        assert_eq!(active_children.load(Ordering::SeqCst), unresponsive_count);

        let started = tokio::time::Instant::now();
        cancel_relays_with_timeout(relays, shared_deadline).await;
        let elapsed = started.elapsed();

        // Allow aborted nested tasks to run their Drop guards on the executor.
        for _ in 0..10 {
            if active_children.load(Ordering::SeqCst) == 0 {
                break;
            }
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(2)).await;
        }

        assert!(
            elapsed < Duration::from_millis(200),
            "expected one shared deadline (~60ms), took {elapsed:?}"
        );
        assert_eq!(active_workers.load(Ordering::SeqCst), 0);
        assert_eq!(active_children.load(Ordering::SeqCst), 0);
        assert_eq!(slots.available_permits(), unresponsive_count);
        assert!(metrics.current_target_bitrates().is_empty());
    }

    #[tokio::test]
    async fn supervise_relay_interrupts_saturated_semaphore_wait_without_spawning() {
        use std::sync::atomic::AtomicUsize;

        let metrics = Arc::new(Metrics::default());
        let telemetry = Arc::new(Telemetry::with_installation_id("test-relay".to_owned()));
        let slots = Arc::new(Semaphore::new(1));
        let held_permit = Arc::clone(&slots)
            .acquire_owned()
            .await
            .expect("saturate semaphore");
        let spawn_count = Arc::new(AtomicUsize::new(0));
        let active_workers = Arc::new(AtomicUsize::new(0));

        let target = TargetConfig {
            id: "test-2".into(),
            name: "SaturatedTarget".to_owned(),
            url: "rtmp://192.0.2.10/live".to_owned(),
            stream_key: "secret".to_owned(),
            public_url: None,
            enabled: true,
            group_id: None,
            platform: Default::default(),
        };

        let (cancel, cancel_rx) = watch::channel(false);
        let spawn_count_clone = Arc::clone(&spawn_count);
        let active_workers_clone = Arc::clone(&active_workers);
        let metrics_clone = Arc::clone(&metrics);
        let slots_clone = Arc::clone(&slots);
        let task = tokio::spawn(async move {
            let _guard = ActiveCounterGuard::new(&active_workers_clone);
            supervise_relay_with(
                metrics_clone,
                telemetry,
                "rtmp://127.0.0.1:1935/live/test".to_owned(),
                target,
                cancel_rx,
                slots_clone,
                move |_, _| {
                    spawn_count_clone.fetch_add(1, Ordering::SeqCst);
                    Err(std::io::Error::other(
                        "cancelled waiter must not spawn ffmpeg",
                    ))
                },
            )
            .await;
        });

        // Wait until the supervisor has registered its target and is blocked on the saturated semaphore.
        let ready_deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while tokio::time::Instant::now() < ready_deadline {
            if metrics.current_target_bitrates().len() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(metrics.current_target_bitrates().len(), 1);
        assert_eq!(spawn_count.load(Ordering::SeqCst), 0);

        // Cancel and release the permit immediately after to verify a cancelled waiter never spawns.
        let _ = cancel.send(true);
        drop(held_permit);

        let started = tokio::time::Instant::now();
        cancel_relays_with_timeout(
            vec![RelayProcess { cancel, task }],
            Duration::from_millis(500),
        )
        .await;
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_millis(200),
            "cancelled permit waiter should exit immediately, took {elapsed:?}"
        );
        assert_eq!(spawn_count.load(Ordering::SeqCst), 0);
        assert_eq!(active_workers.load(Ordering::SeqCst), 0);
        assert_eq!(slots.available_permits(), 1);
        assert!(metrics.current_target_bitrates().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn supervise_relay_terminates_child_releases_slot_and_unregisters_metrics_on_cancel() {
        use std::sync::atomic::AtomicUsize;

        let metrics = Arc::new(Metrics::default());
        let telemetry = Arc::new(Telemetry::with_installation_id(
            "test-relay-child".to_owned(),
        ));
        let slots = Arc::new(Semaphore::new(1));
        let spawned = Arc::new(AtomicUsize::new(0));

        let target = TargetConfig {
            id: "test-3".into(),
            name: "ChildTarget".to_owned(),
            url: "rtmp://192.0.2.10/live".to_owned(),
            stream_key: "secret".to_owned(),
            public_url: None,
            enabled: true,
            group_id: None,
            platform: Default::default(),
        };

        let (cancel, cancel_rx) = watch::channel(false);
        let spawned_clone = Arc::clone(&spawned);
        let metrics_clone = Arc::clone(&metrics);
        let slots_clone = Arc::clone(&slots);
        let task = tokio::spawn(async move {
            supervise_relay_with(
                metrics_clone,
                telemetry,
                "rtmp://127.0.0.1:1935/live/test".to_owned(),
                target,
                cancel_rx,
                slots_clone,
                move |_, _| {
                    spawned_clone.fetch_add(1, Ordering::SeqCst);
                    tokio::process::Command::new("sleep")
                        .arg("60")
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped())
                        .kill_on_drop(true)
                        .spawn()
                },
            )
            .await;
        });

        let ready_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < ready_deadline {
            if spawned.load(Ordering::SeqCst) == 1 && slots.available_permits() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(spawned.load(Ordering::SeqCst), 1);
        assert_eq!(slots.available_permits(), 0);
        assert_eq!(metrics.current_target_bitrates().len(), 1);

        let started = tokio::time::Instant::now();
        cancel_relays_with_timeout(vec![RelayProcess { cancel, task }], Duration::from_secs(2))
            .await;
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_secs(1),
            "expected prompt child termination on cancel, took {elapsed:?}"
        );
        assert_eq!(slots.available_permits(), 1);
        assert!(metrics.current_target_bitrates().is_empty());
    }

    #[tokio::test]
    #[ignore = "requires FFmpeg and an RTMP server on 127.0.0.1:1935"]
    async fn direct_test_publishes_to_local_rtmp_server() {
        let metrics = Arc::new(Metrics::default());
        let running = Arc::new(AtomicBool::new(false));
        let target = TargetConfig {
            id: "test-4".into(),
            name: "Local RTMP integration test".to_owned(),
            url: "rtmp://127.0.0.1:1935/live".to_owned(),
            stream_key: "test-stream".to_owned(),
            public_url: None,
            enabled: true,
            group_id: None,
            platform: Default::default(),
        };

        assert!(run_direct_test(
            Arc::clone(&metrics),
            Arc::clone(&running),
            3,
            vec![target],
        ));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        let mut saw_registered_target = false;
        let mut saw_outbound_traffic = false;
        while tokio::time::Instant::now() < deadline {
            let targets = metrics.current_target_bitrates();
            saw_registered_target |= !targets.is_empty();
            saw_outbound_traffic |= targets.iter().any(|target| target.outbound_bps > 0);
            if !running.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        assert!(saw_registered_target, "test target was never registered");
        assert!(
            saw_outbound_traffic,
            "FFmpeg never reported outbound traffic to the RTMP server"
        );
        assert!(
            !running.load(Ordering::SeqCst),
            "test stream did not finish before the integration-test deadline"
        );
        assert!(metrics.current_target_bitrates().is_empty());
    }
}
