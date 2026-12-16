use crate::web::components::chat_overlay::{
    render_chat_overlay_message, render_chat_overlay_messages,
};
use futures_util::Stream;
use rtmp_core::chat::{ChatHandle, ChatOverlayChange};
use std::collections::{HashMap, VecDeque};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

const OVERLAY_APPEND_HISTORY_LIMIT: usize = 64;
const OVERLAY_BROADCAST_CAPACITY: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlaySseEvent {
    pub event: &'static str,
    pub id: Option<u64>,
    pub data: Arc<str>,
}

impl OverlaySseEvent {
    fn snapshot(revision: u64, html: String) -> Arc<Self> {
        Arc::new(Self {
            event: "chat",
            id: Some(revision),
            data: Arc::from(html),
        })
    }

    fn append(revision: u64, html: String) -> Arc<Self> {
        Arc::new(Self {
            event: "chat_append",
            id: Some(revision),
            data: Arc::from(html),
        })
    }

    fn error() -> Arc<Self> {
        Arc::new(Self {
            event: "chat_error",
            id: None,
            data: Arc::from("unavailable"),
        })
    }
}

#[derive(Debug)]
struct HubState {
    processed_revision: u64,
    last_reset_revision: u64,
    cached_snapshot: Option<Arc<OverlaySseEvent>>,
    append_history: VecDeque<Arc<OverlaySseEvent>>,
}

/// Shared per-`ChatHandle` overlay event coordinator.
///
/// Renders each incremental append or full snapshot once and fans out the
/// `Arc<str>` payload to all connected overlay subscribers.
pub struct ChatOverlayHub {
    instance_id: u64,
    chat: ChatHandle,
    state: Arc<tokio::sync::Mutex<HubState>>,
    snapshot_render_lock: Arc<tokio::sync::Mutex<()>>,
    tx: broadcast::Sender<Arc<OverlaySseEvent>>,
    render_calls: Arc<AtomicU64>,
    snapshot_calls: Arc<AtomicU64>,
    task: JoinHandle<()>,
}

fn hub_registry() -> &'static Mutex<HashMap<u64, Weak<ChatOverlayHub>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<u64, Weak<ChatOverlayHub>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

impl ChatOverlayHub {
    pub fn for_chat(chat: &ChatHandle) -> Arc<Self> {
        let id = chat.instance_id();
        let mut registry = hub_registry()
            .lock()
            .expect("chat overlay hub registry lock poisoned");
        if let Some(existing) = registry.get(&id).and_then(Weak::upgrade) {
            return existing;
        }
        let hub = Self::new(chat.clone());
        registry.insert(id, Arc::downgrade(&hub));
        hub
    }

    pub fn new(chat: ChatHandle) -> Arc<Self> {
        let mut change_rx = chat.subscribe_overlay_changes();
        let initial_revision = chat.overlay_revision();
        let state = Arc::new(tokio::sync::Mutex::new(HubState {
            processed_revision: initial_revision,
            last_reset_revision: initial_revision,
            cached_snapshot: None,
            append_history: VecDeque::new(),
        }));
        let snapshot_render_lock = Arc::new(tokio::sync::Mutex::new(()));
        let (tx, _) = broadcast::channel(OVERLAY_BROADCAST_CAPACITY);
        let render_calls = Arc::new(AtomicU64::new(0));
        let snapshot_calls = Arc::new(AtomicU64::new(0));

        let task_chat = chat.clone();
        let task_state = Arc::clone(&state);
        let task_render_lock = Arc::clone(&snapshot_render_lock);
        let task_tx = tx.clone();
        let task_render_calls = Arc::clone(&render_calls);
        let task_snapshot_calls = Arc::clone(&snapshot_calls);

        let task = tokio::spawn(async move {
            loop {
                match change_rx.recv().await {
                    Ok(ChatOverlayChange::Append {
                        revision,
                        message,
                        highlighted,
                    }) => {
                        {
                            let guard = task_state.lock().await;
                            if revision <= guard.processed_revision {
                                continue;
                            }
                        }
                        let event = match render_chat_overlay_message(message, highlighted).await {
                            Ok(html) => {
                                task_render_calls.fetch_add(1, Ordering::Relaxed);
                                OverlaySseEvent::append(revision, html)
                            }
                            Err(error) => {
                                tracing::warn!("Failed to render chat overlay append: {error:#}");
                                OverlaySseEvent::error()
                            }
                        };
                        let mut guard = task_state.lock().await;
                        if event.id.is_some() {
                            if revision <= guard.processed_revision {
                                continue;
                            }
                            guard.processed_revision = revision;
                            guard.cached_snapshot = None;
                            guard.append_history.push_back(Arc::clone(&event));
                            while guard.append_history.len() > OVERLAY_APPEND_HISTORY_LIMIT {
                                guard.append_history.pop_front();
                            }
                        }
                        let _ = task_tx.send(event);
                    }
                    Ok(ChatOverlayChange::Reset { revision }) => {
                        {
                            let guard = task_state.lock().await;
                            if revision <= guard.processed_revision {
                                continue;
                            }
                        }
                        let event = render_and_cache_snapshot(
                            &task_chat,
                            &task_state,
                            &task_render_lock,
                            &task_render_calls,
                            &task_snapshot_calls,
                            true,
                        )
                        .await;
                        let mut guard = task_state.lock().await;
                        if let Some(id) = event.id {
                            if id > guard.processed_revision {
                                guard.processed_revision = id;
                            }
                            guard.last_reset_revision = guard.last_reset_revision.max(id);
                            guard.append_history.clear();
                            guard.cached_snapshot = Some(Arc::clone(&event));
                        }
                        let _ = task_tx.send(event);
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let event = render_and_cache_snapshot(
                            &task_chat,
                            &task_state,
                            &task_render_lock,
                            &task_render_calls,
                            &task_snapshot_calls,
                            true,
                        )
                        .await;
                        let mut guard = task_state.lock().await;
                        if let Some(id) = event.id {
                            if id > guard.processed_revision {
                                guard.processed_revision = id;
                            }
                            guard.last_reset_revision = guard.last_reset_revision.max(id);
                            guard.append_history.clear();
                            guard.cached_snapshot = Some(Arc::clone(&event));
                        }
                        let _ = task_tx.send(event);
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        Arc::new(Self {
            instance_id: chat.instance_id(),
            chat,
            state,
            snapshot_render_lock,
            tx,
            render_calls,
            snapshot_calls,
            task,
        })
    }

    pub fn render_calls(&self) -> u64 {
        self.render_calls.load(Ordering::Relaxed)
    }

    pub fn snapshot_calls(&self) -> u64 {
        self.snapshot_calls.load(Ordering::Relaxed)
    }

    async fn get_or_render_snapshot(&self) -> Arc<OverlaySseEvent> {
        render_and_cache_snapshot(
            &self.chat,
            &self.state,
            &self.snapshot_render_lock,
            &self.render_calls,
            &self.snapshot_calls,
            false,
        )
        .await
    }

    pub fn subscribe(
        self: Arc<Self>,
        since_revision: Option<u64>,
    ) -> Pin<Box<dyn Stream<Item = OverlaySseEvent> + Send>> {
        let rx = self.tx.subscribe();
        let stream = futures_util::stream::unfold(
            SubscriberState {
                hub: self,
                rx,
                phase: SubscriberPhase::Uninitialized { since_revision },
            },
            |mut state| async move {
                if let SubscriberPhase::Uninitialized { since_revision } = state.phase {
                    state.phase = match since_revision {
                        Some(since) => {
                            let decision = {
                                let guard = state.hub.state.lock().await;
                                if since == guard.processed_revision {
                                    InitialDecision::CaughtUp(since)
                                } else if since < guard.processed_revision
                                    && since >= guard.last_reset_revision
                                    && guard
                                        .append_history
                                        .front()
                                        .and_then(|event| event.id)
                                        .is_some_and(|first| first <= since + 1)
                                    && guard
                                        .append_history
                                        .back()
                                        .and_then(|event| event.id)
                                        .is_some_and(|last| last >= guard.processed_revision)
                                {
                                    let replay = guard
                                        .append_history
                                        .iter()
                                        .filter(|event| event.id.is_some_and(|id| id > since))
                                        .cloned()
                                        .collect::<VecDeque<_>>();
                                    InitialDecision::Replay(replay, guard.processed_revision)
                                } else {
                                    InitialDecision::NeedSnapshot
                                }
                            };
                            match decision {
                                InitialDecision::CaughtUp(rev) => SubscriberPhase::Live {
                                    last_sent_revision: Some(rev),
                                },
                                InitialDecision::Replay(pending, rev) => {
                                    SubscriberPhase::Draining {
                                        pending,
                                        last_sent_revision: Some(rev),
                                    }
                                }
                                InitialDecision::NeedSnapshot => {
                                    let snapshot = state.hub.get_or_render_snapshot().await;
                                    let last_sent_revision = snapshot.id;
                                    let mut pending = VecDeque::with_capacity(1);
                                    pending.push_back(snapshot);
                                    SubscriberPhase::Draining {
                                        pending,
                                        last_sent_revision,
                                    }
                                }
                            }
                        }
                        None => {
                            let snapshot = state.hub.get_or_render_snapshot().await;
                            let last_sent_revision = snapshot.id;
                            let mut pending = VecDeque::with_capacity(1);
                            pending.push_back(snapshot);
                            SubscriberPhase::Draining {
                                pending,
                                last_sent_revision,
                            }
                        }
                    };
                }

                if let SubscriberPhase::Draining {
                    pending,
                    last_sent_revision,
                } = &mut state.phase
                {
                    if let Some(event) = pending.pop_front() {
                        if pending.is_empty() {
                            state.phase = SubscriberPhase::Live {
                                last_sent_revision: *last_sent_revision,
                            };
                        }
                        return Some(((*event).clone(), state));
                    }
                    state.phase = SubscriberPhase::Live {
                        last_sent_revision: *last_sent_revision,
                    };
                }

                let SubscriberPhase::Live { last_sent_revision } = &mut state.phase else {
                    unreachable!("subscriber phase must be Live after initialization and draining");
                };

                loop {
                    match state.rx.recv().await {
                        Ok(event) => {
                            if let (Some(id), Some(last)) = (event.id, *last_sent_revision)
                                && id <= last
                            {
                                continue;
                            }
                            if let Some(id) = event.id {
                                *last_sent_revision = Some(id);
                            }
                            return Some(((*event).clone(), state));
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            let snapshot = state.hub.get_or_render_snapshot().await;
                            if let Some(id) = snapshot.id {
                                *last_sent_revision = Some(id);
                            }
                            return Some(((*snapshot).clone(), state));
                        }
                        Err(broadcast::error::RecvError::Closed) => return None,
                    }
                }
            },
        );
        Box::pin(stream)
    }
}

impl Drop for ChatOverlayHub {
    fn drop(&mut self) {
        self.task.abort();
        if let Ok(mut registry) = hub_registry().lock()
            && registry
                .get(&self.instance_id)
                .is_some_and(|weak| weak.strong_count() == 0)
        {
            registry.remove(&self.instance_id);
        }
    }
}

enum InitialDecision {
    CaughtUp(u64),
    Replay(VecDeque<Arc<OverlaySseEvent>>, u64),
    NeedSnapshot,
}

enum SubscriberPhase {
    Uninitialized {
        since_revision: Option<u64>,
    },
    Draining {
        pending: VecDeque<Arc<OverlaySseEvent>>,
        last_sent_revision: Option<u64>,
    },
    Live {
        last_sent_revision: Option<u64>,
    },
}

struct SubscriberState {
    hub: Arc<ChatOverlayHub>,
    rx: broadcast::Receiver<Arc<OverlaySseEvent>>,
    phase: SubscriberPhase,
}

async fn render_and_cache_snapshot(
    chat: &ChatHandle,
    state: &Arc<tokio::sync::Mutex<HubState>>,
    snapshot_render_lock: &Arc<tokio::sync::Mutex<()>>,
    render_calls: &Arc<AtomicU64>,
    snapshot_calls: &Arc<AtomicU64>,
    force_refresh: bool,
) -> Arc<OverlaySseEvent> {
    let _render_guard = snapshot_render_lock.lock().await;
    if !force_refresh {
        let current_rev = chat.overlay_revision();
        let guard = state.lock().await;
        if let Some(cached) = &guard.cached_snapshot
            && cached.id == Some(current_rev)
        {
            return Arc::clone(cached);
        }
    }

    snapshot_calls.fetch_add(1, Ordering::Relaxed);
    match chat.overlay_snapshot().await {
        Ok(snapshot) => {
            let revision = snapshot.revision;
            match render_chat_overlay_messages(
                snapshot.messages,
                snapshot.pomodoro,
                snapshot.poll,
                snapshot.queued,
                revision,
            )
            .await
            {
                Ok(html) => {
                    render_calls.fetch_add(1, Ordering::Relaxed);
                    let event = OverlaySseEvent::snapshot(revision, html);
                    let mut guard = state.lock().await;
                    if revision >= guard.processed_revision {
                        guard.cached_snapshot = Some(Arc::clone(&event));
                    }
                    event
                }
                Err(error) => {
                    tracing::warn!("Failed to render chat overlay snapshot: {error:#}");
                    OverlaySseEvent::error()
                }
            }
        }
        Err(error) => {
            tracing::warn!("Failed to snapshot chat for overlay update: {error:#}");
            OverlaySseEvent::error()
        }
    }
}

pub fn subscribe_overlay_events(
    chat: ChatHandle,
    since_revision: Option<u64>,
) -> Pin<Box<dyn Stream<Item = OverlaySseEvent> + Send>> {
    ChatOverlayHub::for_chat(&chat).subscribe(since_revision)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use rtmp_core::chat::{EnqueueOutcome, IncomingChatMessage, Source};
    use rtmp_core::config::ChatSettings;
    use rtmp_core::metrics::Metrics;
    use rtmp_core::server::preview::{StreamState, StreamStatus};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use tokio::sync::watch;

    static NEXT_TEST_DB: AtomicU64 = AtomicU64::new(1);

    struct TestChat {
        chat: ChatHandle,
        dir: PathBuf,
    }

    impl Drop for TestChat {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    async fn spawn_test_chat(queue_mode: bool, capacity: usize) -> TestChat {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = NEXT_TEST_DB.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rtmp-web-overlay-hub-test-{}-{unique}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("chat.sqlite3");
        let (_tx, status_rx) = watch::channel(StreamStatus {
            state: StreamState::Offline,
        });
        let chat = ChatHandle::spawn(
            &db_path,
            capacity,
            10,
            reqwest::Client::new(),
            Arc::new(Metrics::default()),
            status_rx,
        )
        .await
        .unwrap();
        chat.apply_config(ChatSettings {
            queue_mode,
            queue_capacity: capacity,
            ..ChatSettings::default()
        })
        .await
        .unwrap();
        TestChat { chat, dir }
    }

    fn msg(id: &str, text: &str) -> IncomingChatMessage {
        IncomingChatMessage {
            source: Source::Twitch,
            external_id: id.to_string(),
            author: format!("Author-{id}"),
            user_id: Some(format!("uid-{id}")),
            text: text.to_string(),
            parts: Vec::new(),
            avatar_url: None,
            sent_at: None,
        }
    }

    async fn next_event(
        stream: &mut Pin<Box<dyn Stream<Item = OverlaySseEvent> + Send>>,
    ) -> OverlaySseEvent {
        tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("timed out waiting for overlay SSE event")
            .expect("overlay SSE stream closed unexpectedly")
    }

    #[tokio::test]
    async fn steady_append_is_incremental_and_shared_across_subscribers() {
        let test = spawn_test_chat(false, 50).await;
        for i in 0..25 {
            assert_eq!(
                test.chat
                    .enqueue(msg(&format!("seed-{i}"), &format!("Seed message {i}")))
                    .await
                    .unwrap(),
                EnqueueOutcome::Accepted
            );
        }

        let hub = ChatOverlayHub::for_chat(&test.chat);
        let caught_up_rev = test.chat.overlay_revision();
        let mut subscribers = (0..8)
            .map(|_| Arc::clone(&hub).subscribe(Some(caught_up_rev)))
            .collect::<Vec<_>>();

        assert_eq!(
            test.chat
                .enqueue(msg("live-1", "Incremental hello"))
                .await
                .unwrap(),
            EnqueueOutcome::Accepted
        );

        let mut events = Vec::new();
        for sub in &mut subscribers {
            events.push(next_event(sub).await);
        }

        let first = &events[0];
        assert_eq!(first.event, "chat_append");
        assert_eq!(first.id, Some(caught_up_rev + 1));
        assert!(first.data.contains("Incremental hello"));
        assert!(first.data.contains("data-highlighted=\"false\""));
        assert!(!first.data.contains("Seed message 0"));
        assert!(!first.data.contains("id=\"chat-overlay-messages\""));

        // All 8 subscribers share the exact same Arc<str> and single render call.
        for event in &events[1..] {
            assert_eq!(event, first);
            assert!(Arc::ptr_eq(&event.data, &first.data));
        }
        assert_eq!(hub.render_calls(), 1);
        assert_eq!(hub.snapshot_calls(), 0);
    }

    #[tokio::test]
    async fn initial_snapshot_is_coherent_and_shared() {
        let test = spawn_test_chat(false, 50).await;
        test.chat.enqueue(msg("m1", "First message")).await.unwrap();
        test.chat
            .enqueue(msg("m2", "Second message"))
            .await
            .unwrap();

        let hub = ChatOverlayHub::for_chat(&test.chat);
        let expected_rev = test.chat.overlay_revision();
        let mut sub1 = Arc::clone(&hub).subscribe(None);
        let mut sub2 = Arc::clone(&hub).subscribe(None);

        let ev1 = next_event(&mut sub1).await;
        let ev2 = next_event(&mut sub2).await;

        assert_eq!(ev1.event, "chat");
        assert_eq!(ev1.id, Some(expected_rev));
        assert!(
            ev1.data
                .contains(&format!("data-overlay-revision=\"{expected_rev}\""))
        );
        assert!(ev1.data.contains("First message"));
        assert!(ev1.data.contains("Second message"));
        assert!(ev1.data.find("First message") < ev1.data.find("Second message"));
        assert!(Arc::ptr_eq(&ev1.data, &ev2.data));
        assert_eq!(hub.snapshot_calls(), 1);
        assert_eq!(hub.render_calls(), 1);
    }

    #[tokio::test]
    async fn queue_mode_preserves_highlighting_preview_limit_eviction_and_ack() {
        let test = spawn_test_chat(true, 12).await;
        let hub = ChatOverlayHub::for_chat(&test.chat);
        let start_rev = test.chat.overlay_revision();
        let mut sub = Arc::clone(&hub).subscribe(Some(start_rev));

        // 1st message is highlighted (on-air).
        test.chat.enqueue(msg("q1", "On air")).await.unwrap();
        let ev1 = next_event(&mut sub).await;
        assert_eq!(ev1.event, "chat_append");
        assert!(ev1.data.contains("On air"));
        assert!(ev1.data.contains("data-highlighted=\"true\""));

        // Messages 2..=10 are appended as non-highlighted.
        for i in 2..=10 {
            test.chat
                .enqueue(msg(&format!("q{i}"), &format!("Queued {i}")))
                .await
                .unwrap();
            let ev = next_event(&mut sub).await;
            assert_eq!(ev.event, "chat_append");
            assert!(ev.data.contains(&format!("Queued {i}")));
            assert!(ev.data.contains("data-highlighted=\"false\""));
        }

        // Messages 11 and 12 are beyond the 10-item overlay preview; no overlay event needed.
        let rev_at_10 = test.chat.overlay_revision();
        test.chat.enqueue(msg("q11", "Queued 11")).await.unwrap();
        test.chat.enqueue(msg("q12", "Queued 12")).await.unwrap();
        assert_eq!(test.chat.overlay_revision(), rev_at_10);

        // Message 13 triggers eviction of oldest waiting (q2), forcing a full reset snapshot.
        test.chat.enqueue(msg("q13", "Queued 13")).await.unwrap();
        let ev_evict = next_event(&mut sub).await;
        assert_eq!(ev_evict.event, "chat");
        assert!(ev_evict.data.contains("On air"));
        assert!(!ev_evict.data.contains("Queued 2"));
        assert!(ev_evict.data.contains("Queued 3"));

        // Acknowledging q1 promotes q3 to highlighted via full reset snapshot.
        let snapshot = test.chat.snapshot().await.unwrap();
        let first_id = snapshot.messages[0].id;
        assert!(test.chat.acknowledge(first_id).await.unwrap());
        let ev_ack = next_event(&mut sub).await;
        assert_eq!(ev_ack.event, "chat");
        assert!(!ev_ack.data.contains("On air"));
        assert!(ev_ack.data.contains("Queued 3"));
        assert!(ev_ack.data.contains("data-highlighted=\"true\""));
    }

    #[tokio::test]
    async fn clear_resets_and_next_append_is_highlighted() {
        let test = spawn_test_chat(false, 50).await;
        test.chat.enqueue(msg("c1", "Before clear")).await.unwrap();
        let hub = ChatOverlayHub::for_chat(&test.chat);
        let mut sub = Arc::clone(&hub).subscribe(Some(test.chat.overlay_revision()));

        test.chat.clear_messages().await.unwrap();
        let ev_clear = next_event(&mut sub).await;
        assert_eq!(ev_clear.event, "chat");
        assert!(ev_clear.data.contains("data-chat-overlay-empty=\"true\""));
        assert!(!ev_clear.data.contains("Before clear"));

        test.chat.enqueue(msg("c2", "After clear")).await.unwrap();
        let ev_after = next_event(&mut sub).await;
        assert_eq!(ev_after.event, "chat_append");
        assert!(ev_after.data.contains("After clear"));
        assert!(ev_after.data.contains("data-highlighted=\"true\""));
    }

    #[tokio::test]
    async fn pomodoro_and_poll_transitions_resync_display() {
        let test = spawn_test_chat(false, 50).await;
        test.chat.enqueue(msg("p1", "Visible chat")).await.unwrap();
        let hub = ChatOverlayHub::for_chat(&test.chat);
        let mut sub = Arc::clone(&hub).subscribe(Some(test.chat.overlay_revision()));

        // Start pomodoro -> full reset with focus banner and 1 message waiting.
        test.chat
            .start_pomodoro("Deep focus".into(), 300)
            .await
            .unwrap();
        let ev_pomo = next_event(&mut sub).await;
        assert_eq!(ev_pomo.event, "chat");
        assert!(ev_pomo.data.contains("id=\"chat-overlay-pomodoro\""));
        assert!(ev_pomo.data.contains("1 message waiting"));
        assert!(!ev_pomo.data.contains("Visible chat"));

        // Message during pomodoro updates waiting count via full reset without materializing messages.
        test.chat.enqueue(msg("p2", "While focused")).await.unwrap();
        let ev_pomo_wait = next_event(&mut sub).await;
        assert_eq!(ev_pomo_wait.event, "chat");
        assert!(ev_pomo_wait.data.contains("2 messages waiting"));

        // Stop pomodoro -> restores messages.
        test.chat.stop_pomodoro().await.unwrap();
        let ev_pomo_stop = next_event(&mut sub).await;
        assert_eq!(ev_pomo_stop.event, "chat");
        assert!(!ev_pomo_stop.data.contains("id=\"chat-overlay-pomodoro\""));
        assert!(ev_pomo_stop.data.contains("Visible chat"));
        assert!(ev_pomo_stop.data.contains("While focused"));

        // Start poll -> shows poll banner.
        test.chat
            .start_poll(
                "Best language?".into(),
                vec!["Rust".into(), "Go".into()],
                30,
            )
            .await
            .unwrap();
        let ev_poll = next_event(&mut sub).await;
        assert_eq!(ev_poll.event, "chat");
        assert!(ev_poll.data.contains("id=\"chat-overlay-poll\""));
        assert!(ev_poll.data.contains("Best language?"));

        // Vote updates poll count.
        test.chat.enqueue(msg("vote-1", "1")).await.unwrap();
        let ev_vote = next_event(&mut sub).await;
        assert_eq!(ev_vote.event, "chat");
        assert!(ev_vote.data.contains("1 votes"));

        // Stop & clear poll restores messages.
        test.chat.stop_poll().await.unwrap();
        let ev_poll_stop = next_event(&mut sub).await;
        assert_eq!(ev_poll_stop.event, "chat");
        assert!(ev_poll_stop.data.contains("Poll results"));

        test.chat.clear_poll().await.unwrap();
        let ev_poll_clear = next_event(&mut sub).await;
        assert_eq!(ev_poll_clear.event, "chat");
        assert!(!ev_poll_clear.data.contains("id=\"chat-overlay-poll\""));
        assert!(ev_poll_clear.data.contains("Visible chat"));
    }

    #[tokio::test]
    async fn reconnect_replays_missed_appends_or_resyncs_after_reset_or_overflow() {
        let test = spawn_test_chat(false, 200).await;
        let hub = ChatOverlayHub::for_chat(&test.chat);
        let mut anchor = Arc::clone(&hub).subscribe(Some(test.chat.overlay_revision()));

        test.chat.enqueue(msg("r1", "Msg 1")).await.unwrap();
        let ev1 = next_event(&mut anchor).await;
        let rev_after_1 = ev1.id.unwrap();

        // Client disconnects at rev_after_1 while 2 appends happen.
        test.chat.enqueue(msg("r2", "Msg 2")).await.unwrap();
        let _ = next_event(&mut anchor).await;
        test.chat.enqueue(msg("r3", "Msg 3")).await.unwrap();
        let ev3 = next_event(&mut anchor).await;
        let rev_after_3 = ev3.id.unwrap();

        // Reconnecting with `since = Some(rev_after_1)` replays r2 and r3 incrementally.
        let mut reconnected = Arc::clone(&hub).subscribe(Some(rev_after_1));
        let replay2 = next_event(&mut reconnected).await;
        let replay3 = next_event(&mut reconnected).await;
        assert_eq!(replay2.event, "chat_append");
        assert!(replay2.data.contains("Msg 2"));
        assert_eq!(replay3.event, "chat_append");
        assert_eq!(replay3.id, Some(rev_after_3));
        assert!(replay3.data.contains("Msg 3"));

        // If a reset occurs while disconnected, reconnecting with old revision gets a full snapshot.
        test.chat.clear_messages().await.unwrap();
        let ev_clear = next_event(&mut anchor).await;
        let rev_after_clear = ev_clear.id.unwrap();
        let mut after_reset = Arc::clone(&hub).subscribe(Some(rev_after_3));
        let resync = next_event(&mut after_reset).await;
        assert_eq!(resync.event, "chat");
        assert_eq!(resync.id, Some(rev_after_clear));
        assert!(resync.data.contains("data-chat-overlay-empty=\"true\""));

        // If more than OVERLAY_APPEND_HISTORY_LIMIT appends occur, reconnect falls back to full snapshot.
        for i in 0..(OVERLAY_APPEND_HISTORY_LIMIT + 5) {
            test.chat
                .enqueue(msg(&format!("burst-{i}"), &format!("Burst {i}")))
                .await
                .unwrap();
            let _ = next_event(&mut anchor).await;
        }
        let mut after_overflow = Arc::clone(&hub).subscribe(Some(rev_after_clear));
        let overflow_resync = next_event(&mut after_overflow).await;
        assert_eq!(overflow_resync.event, "chat");
        assert!(overflow_resync.data.contains("Burst 0"));
        assert!(
            overflow_resync
                .data
                .contains(&format!("Burst {}", OVERLAY_APPEND_HISTORY_LIMIT + 4))
        );

        // Future revision (e.g. after server restart) also triggers full snapshot.
        let mut after_restart = Arc::clone(&hub).subscribe(Some(u64::MAX));
        let restart_resync = next_event(&mut after_restart).await;
        assert_eq!(restart_resync.event, "chat");
    }

    #[tokio::test]
    async fn steady_append_payload_size_is_independent_of_history_length() {
        let small = spawn_test_chat(false, 50).await;
        for i in 0..10 {
            small
                .chat
                .enqueue(msg(&format!("s-{i}"), "History row"))
                .await
                .unwrap();
        }
        let small_hub = ChatOverlayHub::for_chat(&small.chat);
        let mut small_sub = Arc::clone(&small_hub).subscribe(Some(small.chat.overlay_revision()));

        let large = spawn_test_chat(false, 500).await;
        for i in 0..200 {
            large
                .chat
                .enqueue(msg(&format!("l-{i}"), "History row"))
                .await
                .unwrap();
        }
        let large_hub = ChatOverlayHub::for_chat(&large.chat);
        let mut large_sub = Arc::clone(&large_hub).subscribe(Some(large.chat.overlay_revision()));

        small
            .chat
            .enqueue(msg("probe", "Identical payload"))
            .await
            .unwrap();
        large
            .chat
            .enqueue(msg("probe", "Identical payload"))
            .await
            .unwrap();

        let small_ev = next_event(&mut small_sub).await;
        let large_ev = next_event(&mut large_sub).await;

        assert_eq!(small_ev.event, "chat_append");
        assert_eq!(large_ev.event, "chat_append");
        assert_eq!(small_ev.data.len(), large_ev.data.len());
        assert_eq!(small_hub.snapshot_calls(), 0);
        assert_eq!(large_hub.snapshot_calls(), 0);

        // During pomodoro, overlay_snapshot does not materialize stored messages.
        large
            .chat
            .start_pomodoro("Focus".into(), 120)
            .await
            .unwrap();
        let snap = large.chat.overlay_snapshot().await.unwrap();
        assert!(snap.messages.is_empty());
        assert_eq!(snap.queued, 201);
        assert!(snap.pomodoro.is_some());
    }
}
