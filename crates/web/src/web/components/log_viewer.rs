use crate::web::components::{chat_automations::automation_log, webhook_audit::webhook_audit};
use rtmp_core::log_buffer::{self, LogBuffer, LogEntry};
use std::collections::VecDeque;
use std::sync::Arc;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};
use topcoat::{
    Result,
    context::Cx,
    runtime::{connected, shard},
    view::{View, component, emit, live, view},
};

const LOG_PANELS: &[(&str, &str)] = &[
    ("system", "SYSTEM LOG"),
    ("handlers", "HANDLERS LOG"),
    ("webhooks", "WEBHOOK LOGS"),
];

#[component]
pub async fn log_viewer(cx: &Cx) -> Result<impl View> {
    Ok(view! {
        <rtmp-settings-panels class="hud-panel h-full !gap-0 overflow-hidden">
            <div
                role="tablist"
                aria-label="Log panels"
                class="flex shrink-0 items-center gap-1 overflow-x-auto border-b border-border px-2 py-1.5"
            >
                for (index, (id, label)) in LOG_PANELS.iter().enumerate() {
                    <button
                        type="button"
                        role="tab"
                        id=(format!("logs-tab-{id}"))
                        aria-controls=(format!("logs-panel-{id}"))
                        aria-selected=(if index == 0 { "true" } else { "false" })
                        tabindex=(if index == 0 { "0" } else { "-1" })
                        class="hud-label shrink-0 cursor-pointer rounded-[3px] px-2.5 py-0.5 whitespace-nowrap transition-colors hover:bg-white/5 hover:text-foreground focus-visible:outline-2 focus-visible:outline-ring aria-selected:bg-foreground/10 aria-selected:text-foreground"
                    >
                        (*label)
                    </button>
                }
            </div>
            #[key(*id)]
            for (index, (id, _)) in LOG_PANELS.iter().enumerate() {
                <div
                    id=(format!("logs-panel-{id}"))
                    role="tabpanel"
                    aria-labelledby=(format!("logs-tab-{id}"))
                    hidden=(index != 0)
                    class="min-h-0 flex-1 overflow-hidden [&:not([hidden])]:flex [&:not([hidden])]:flex-col"
                >
                    match *id {
                        "system" => {
                            system_log_stream()
                        }
                        "handlers" => {
                            automation_log()
                        }
                        "webhooks" => {
                            webhook_audit()
                        }
                        _ => {

                        }
                    }
                </div>
            }
        </rtmp-settings-panels>
    })
}

struct FormattedLogRow {
    id: u64,
    class: &'static str,
    text: String,
}

fn format_log_row(entry: &LogEntry) -> Arc<FormattedLogRow> {
    let class = match entry.level.as_str() {
        "ERROR" => "text-red-400",
        "WARN" => "text-amber-300",
        _ => "text-emerald-200/80",
    };
    let text = format!(
        "{} {:5} {} — {}",
        rtmp_core::util::format_time_compact(entry.timestamp_ms),
        entry.level,
        entry.target,
        entry.message,
    );
    Arc::new(FormattedLogRow {
        id: entry.id,
        class,
        text,
    })
}

struct LogViewerState {
    rows: VecDeque<Arc<FormattedLogRow>>,
    last_id: Option<u64>,
    formatted_rows: usize,
}

impl LogViewerState {
    fn from_snapshot(entries: Vec<Arc<LogEntry>>) -> Self {
        let mut state = Self {
            rows: VecDeque::with_capacity(log_buffer::CAPACITY),
            last_id: None,
            formatted_rows: 0,
        };
        state.apply_snapshot(entries);
        state
    }

    fn push_entry(&mut self, entry: &LogEntry) -> bool {
        if self.last_id.is_some_and(|last| entry.id <= last) {
            return false;
        }
        if self.rows.len() == log_buffer::CAPACITY {
            self.rows.pop_front();
        }
        self.rows.push_back(format_log_row(entry));
        self.formatted_rows += 1;
        self.last_id = Some(entry.id);
        true
    }

    fn apply_snapshot(&mut self, snapshot: Vec<Arc<LogEntry>>) -> bool {
        let start = snapshot.len().saturating_sub(log_buffer::CAPACITY);
        let tail = &snapshot[start..];
        if tail.is_empty() {
            if self.rows.is_empty() {
                return false;
            }
            self.rows.clear();
            self.last_id = None;
            return true;
        }
        if self.rows.len() == tail.len()
            && self.rows.front().map(|row| row.id) == tail.first().map(|entry| entry.id)
            && self.last_id == tail.last().map(|entry| entry.id)
        {
            return false;
        }

        let mut next_rows = VecDeque::with_capacity(log_buffer::CAPACITY);
        for entry in tail {
            while self.rows.front().is_some_and(|row| row.id < entry.id) {
                self.rows.pop_front();
            }
            if self.rows.front().is_some_and(|row| row.id == entry.id) {
                next_rows.push_back(self.rows.pop_front().expect("checked front"));
            } else {
                next_rows.push_back(format_log_row(entry));
                self.formatted_rows += 1;
            }
        }
        self.rows = next_rows;
        self.last_id = self.rows.back().map(|row| row.id);
        true
    }
}

#[shard]
async fn system_log_stream(cx: &Cx) -> Result<impl View> {
    let logs = log_buffer::global().map_err(topcoat::Error::from_anyhow)?;
    Ok(system_log_stream_view(cx, logs, connected(cx)))
}

#[doc(hidden)]
pub fn system_log_stream_view(cx: &Cx, logs: Arc<LogBuffer>, stay_connected: bool) -> impl View {
    topcoat::view::internal::ScopeView::new(live! {
        let (initial_snapshot, mut changed) = if stay_connected {
            let (snapshot, rx) = logs.subscribe_with_snapshot();
            (snapshot, Some(rx))
        } else {
            (logs.snapshot_shared(), None)
        };
        let mut state = LogViewerState::from_snapshot(initial_snapshot);
        loop {
            let rows: Vec<Arc<FormattedLogRow>> = state.rows.iter().cloned().collect();
            let token = emit! {
                <div
                    role="log"
                    aria-live="polite"
                    class="hud-scanlines min-h-0 flex-1 overflow-auto bg-black/80 p-4 font-mono text-xs leading-5 text-signal/80"
                >
                    <div>
                        if rows.is_empty() {
                            <div class="text-muted-foreground">
                                "// Waiting for log entries…"
                            </div>
                        }
                        for row in rows {
                            <div class=(row.class)>(row.text.as_str())</div>
                        }
                    </div>
                </div>
            }?;
            let Some(rx) = changed.as_mut() else {
                break Ok(token);
            };
            let closed = loop {
                let mut updated = false;
                let mut lagged = false;
                match rx.recv().await {
                    Ok(entry) => {
                        updated |= state.push_entry(&entry);
                    }
                    Err(RecvError::Lagged(_)) => {
                        lagged = true;
                    }
                    Err(RecvError::Closed) => break true,
                }
                if !lagged {
                    loop {
                        match rx.try_recv() {
                            Ok(entry) => {
                                updated |= state.push_entry(&entry);
                            }
                            Err(TryRecvError::Empty) => break,
                            Err(TryRecvError::Lagged(_)) => {
                                lagged = true;
                                break;
                            }
                            Err(TryRecvError::Closed) => break,
                        }
                    }
                }
                if lagged {
                    let (snapshot, fresh_rx) = logs.subscribe_with_snapshot();
                    *rx = fresh_rx;
                    updated |= state.apply_snapshot(snapshot);
                }
                if updated {
                    break false;
                }
            };
            if closed {
                break Ok(token);
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::poll_fn;
    use std::pin::Pin;
    use std::task::{Context, Poll, Waker};

    fn make_entry(seq: usize) -> LogEntry {
        LogEntry {
            id: 0,
            timestamp_ms: 1_700_000_000_000 + (seq as u128) * 1_000,
            level: match seq % 3 {
                0 => "ERROR",
                1 => "WARN",
                _ => "INFO",
            }
            .to_owned(),
            target: "rtmp_core::test".to_owned(),
            message: format!("event-{seq}"),
        }
    }

    fn expected_lines(buffer: &LogBuffer) -> Vec<String> {
        buffer
            .snapshot()
            .iter()
            .map(|entry| {
                format!(
                    "{} {:5} {} — {}",
                    rtmp_core::util::format_time_compact(entry.timestamp_ms),
                    entry.level,
                    entry.target,
                    entry.message,
                )
            })
            .collect()
    }

    fn extract_lines(html: &str) -> Vec<&str> {
        let mut lines = Vec::new();
        let mut rest = html;
        while let Some(pos) = rest.find("<div class=\"text-") {
            let after_open = &rest[pos..];
            let Some(gt) = after_open.find('>') else {
                break;
            };
            let content = &after_open[gt + 1..];
            let Some(end) = content.find("</div>") else {
                break;
            };
            lines.push(&content[..end]);
            rest = &content[end + "</div>".len()..];
        }
        lines
    }

    async fn drain_swaps<V: View>(mut view: Pin<&mut V>, cx: &Cx, last_html: &mut String) -> usize {
        tokio::task::unconstrained(async {
            let waker = Waker::noop();
            let mut poll_cx = Context::from_waker(waker);
            let mut swaps = 0usize;
            loop {
                match view.as_mut().poll_swap(&mut poll_cx) {
                    Poll::Ready(Ok(Some(swap))) => {
                        *last_html = swap.replacement.render(cx);
                        swaps += 1;
                    }
                    Poll::Ready(Ok(None)) | Poll::Pending => break,
                    Poll::Ready(Err(error)) => panic!("log viewer swap failed: {error:#}"),
                }
            }
            swaps
        })
        .await
    }

    #[tokio::test]
    async fn ordinary_updates_avoid_snapshots_and_bound_history() {
        let buffer = Arc::new(LogBuffer::new());
        for seq in 0..log_buffer::CAPACITY {
            buffer.push(make_entry(seq));
        }

        let cx = Cx::new();
        let mut view = Box::pin(system_log_stream_view(&cx, Arc::clone(&buffer), true));
        let first = poll_fn(|wcx| view.as_mut().poll_first(wcx))
            .await
            .expect("initial render");
        let mut html = first.content.render(&cx);
        let snapshots_after_init = buffer.snapshot_count();
        assert_eq!(snapshots_after_init, 1);

        for seq in log_buffer::CAPACITY..log_buffer::CAPACITY + 25 {
            buffer.push(make_entry(seq));
            let swaps = drain_swaps(view.as_mut(), &cx, &mut html).await;
            assert_eq!(swaps, 1);
        }

        // Ordinary delivered updates must not re-snapshot the ring.
        assert_eq!(buffer.snapshot_count(), snapshots_after_init);

        let actual = extract_lines(&html);
        let expected = expected_lines(&buffer);
        assert_eq!(actual.len(), log_buffer::CAPACITY);
        assert_eq!(
            actual,
            expected.iter().map(String::as_str).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn burst_smaller_than_capacity_coalesces_without_snapshot() {
        let buffer = Arc::new(LogBuffer::new());
        for seq in 0..10 {
            buffer.push(make_entry(seq));
        }

        let cx = Cx::new();
        let mut view = Box::pin(system_log_stream_view(&cx, Arc::clone(&buffer), true));
        let first = poll_fn(|wcx| view.as_mut().poll_first(wcx))
            .await
            .expect("initial render");
        let mut html = first.content.render(&cx);
        let snapshots_after_init = buffer.snapshot_count();

        for seq in 10..60 {
            buffer.push(make_entry(seq));
        }

        let swaps = drain_swaps(view.as_mut(), &cx, &mut html).await;
        assert_eq!(swaps, 1, "queued burst should coalesce into a single swap");
        assert_eq!(buffer.snapshot_count(), snapshots_after_init);

        let actual = extract_lines(&html);
        let expected = expected_lines(&buffer);
        assert_eq!(
            actual,
            expected.iter().map(String::as_str).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn lagged_burst_recovers_ordered_tail_in_one_snapshot() {
        let buffer = Arc::new(LogBuffer::new());
        for seq in 0..log_buffer::CAPACITY {
            buffer.push(make_entry(seq));
        }

        let cx = Cx::new();
        let mut view = Box::pin(system_log_stream_view(&cx, Arc::clone(&buffer), true));
        let first = poll_fn(|wcx| view.as_mut().poll_first(wcx))
            .await
            .expect("initial render");
        let mut html = first.content.render(&cx);
        let snapshots_after_init = buffer.snapshot_count();

        let burst_len = log_buffer::CAPACITY + 150;
        for seq in log_buffer::CAPACITY..log_buffer::CAPACITY + burst_len {
            buffer.push(make_entry(seq));
        }

        let swaps = drain_swaps(view.as_mut(), &cx, &mut html).await;
        assert_eq!(swaps, 1, "lagged burst should recover in a single swap");
        assert_eq!(
            buffer.snapshot_count(),
            snapshots_after_init + 1,
            "lagged burst should perform exactly one recovery snapshot"
        );

        let actual = extract_lines(&html);
        let expected = expected_lines(&buffer);
        assert_eq!(actual.len(), log_buffer::CAPACITY);
        assert_eq!(
            actual,
            expected.iter().map(String::as_str).collect::<Vec<_>>()
        );

        // Subsequent ordinary entry resumes incremental delivery with no snapshot.
        let snapshots_after_recovery = buffer.snapshot_count();
        buffer.push(make_entry(log_buffer::CAPACITY + burst_len));
        let swaps = drain_swaps(view.as_mut(), &cx, &mut html).await;
        assert_eq!(swaps, 1);
        assert_eq!(buffer.snapshot_count(), snapshots_after_recovery);

        let actual = extract_lines(&html);
        let expected = expected_lines(&buffer);
        assert_eq!(
            actual,
            expected.iter().map(String::as_str).collect::<Vec<_>>()
        );
    }

    #[test]
    fn viewer_state_deduplicates_and_reuses_overlapping_rows() {
        let entries: Vec<Arc<LogEntry>> = (1..=5)
            .map(|id| {
                let mut entry = make_entry(id as usize);
                entry.id = id;
                Arc::new(entry)
            })
            .collect();
        let mut state = LogViewerState::from_snapshot(entries[..3].to_vec());
        assert_eq!(state.formatted_rows, 3);

        // Duplicate or older IDs are ignored.
        assert!(!state.push_entry(&entries[1]));
        assert!(!state.push_entry(&entries[2]));
        assert_eq!(state.formatted_rows, 3);

        // Snapshot overlapping IDs 2..=5 only formats 4 and 5.
        assert!(state.apply_snapshot(entries[1..].to_vec()));
        assert_eq!(state.formatted_rows, 5);
        assert_eq!(
            state.rows.iter().map(|row| row.id).collect::<Vec<_>>(),
            vec![2, 3, 4, 5]
        );
    }
}
