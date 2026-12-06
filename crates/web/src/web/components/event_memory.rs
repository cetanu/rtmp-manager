use crate::web::components::ui::button::{ButtonSize, ButtonVariant, button_variants};
use rtmp_core::chat::automations::{AutomationMemoryGroup, AutomationTrigger};
use rtmp_core::server::state::AppHandle;
use topcoat::{
    Result,
    context::{Cx, context},
    runtime::{connected, shard, signal},
    view::{View, component, element_id, emit, live, view},
};

fn trigger_badge_class(trigger: AutomationTrigger) -> &'static str {
    match trigger {
        AutomationTrigger::Chat => {
            "rounded border border-border bg-white/5 px-1.5 py-0.5 font-mono text-[11px] tracking-[0.12em] text-signal uppercase"
        }
        AutomationTrigger::Webhook => {
            "rounded border border-border bg-white/5 px-1.5 py-0.5 font-mono text-[11px] tracking-[0.12em] text-info uppercase"
        }
        AutomationTrigger::Internal => {
            "rounded border border-border bg-white/5 px-1.5 py-0.5 font-mono text-[11px] tracking-[0.12em] text-warn uppercase"
        }
    }
}

#[component]
pub async fn memory_button(cx: &Cx) -> Result<impl View> {
    let opened = signal(cx, || false);
    let dialog_id = element_id(cx);
    let title_id = element_id(cx);
    let outline = button_variants(ButtonVariant::Outline, ButtonSize::Md);
    Ok(view! {
        <div>
            <button
                type="button"
                class=(outline.clone())
                commandfor=(&dialog_id)
                command="show-modal"
                aria-haspopup="dialog"
                data-memory-button=""
            >
                "Memory"
            </button>
            <dialog
                id=(&dialog_id)
                aria-labelledby=(&title_id)
                closedby="any"
                :open=$(opened.get())
                @toggle=$(move |_event| {
                    opened.set(
                        raw!(
                            "cx.hydrate(document.getElementById(${dialog_id}.toString()).open)",
                            false,
                        ),
                    );
                })
                class="fixed inset-0 m-auto max-h-[90dvh] w-[calc(100%-2rem)] max-w-4xl overflow-y-auto rounded-lg border border-border bg-background p-6 text-foreground shadow-lg backdrop:bg-black/60"
            >
                <div class="flex flex-col gap-4">
                    <div class="flex flex-wrap items-center justify-between gap-2">
                        <h2
                            id=(&title_id)
                            class="hud-label font-semibold text-foreground"
                        >
                            "Memory"
                        </h2>
                        <button
                            type="button"
                            class=(outline)
                            commandfor=(&dialog_id)
                            command="close"
                        >
                            "Close"
                        </button>
                    </div>
                    <p class="hud-description">
                        "Current persistent state saved by event handlers. Shared handler data is stored in "
                        <code class="font-mono text-foreground">"state"</code>
                        " and per-account chat data in "
                        <code class="font-mono text-foreground">"viewer"</code>
                        "."
                    </p>
                    memory_modal_content(open: $(opened.get()))
                </div>
            </dialog>
        </div>
    })
}

#[shard]
async fn memory_modal_content(cx: &Cx, open: bool) -> Result<impl View> {
    let stay_connected = open && connected(cx);
    memory_inspector_view(cx, open, stay_connected)
}

#[doc(hidden)]
pub fn memory_inspector_view(cx: &Cx, open: bool, stay_connected: bool) -> Result<impl View> {
    Ok(topcoat::view::internal::ScopeView::new(live! {
        if !open {
            let token = emit! {}?;
            return Ok(token);
        }
        let app: &AppHandle = context(cx);
        let mut changes = app.chat.subscribe_automation_memory_changes();
        loop {
            changes.borrow_and_update();
            let groups = app
                .chat
                .automation_memory()
                .await
                .map_err(topcoat::Error::from_anyhow)?;
            let token = emit! { memory_list(groups: groups) }?;
            if !stay_connected || changes.changed().await.is_err() {
                break Ok(token);
            }
        }
    }))
}

#[component]
async fn memory_list(cx: &Cx, groups: Vec<AutomationMemoryGroup>) -> Result<impl View> {
    Ok(view! {
        <div class="flex flex-col gap-3" data-memory-list="">
            if groups.is_empty() {
                <p class="hud-description">"No persistent state stored yet."</p>
            } else {
                #[key(group.automation_id)]
                for group in groups {
                    <div
                        class="flex flex-col gap-3 rounded-md border border-border p-3"
                        data-memory-group=(group.automation_id.to_string())
                    >
                        <div class="flex flex-wrap items-center justify-between gap-2">
                            <h3 class="font-medium text-foreground">
                                (group.automation_name)
                            </h3>
                            <span class=(trigger_badge_class(group.trigger))>
                                (group.trigger.as_str())
                            </span>
                        </div>
                        <div class="flex flex-col gap-2">
                            #[key(entry.scope.clone())]
                            for entry in group.entries {
                                <div
                                    class="flex flex-col gap-1"
                                    data-memory-scope=(entry.scope.clone())
                                >
                                    <div class="flex flex-wrap items-center gap-2">
                                        if entry.scope == "global" {
                                            <code class="font-mono text-xs text-foreground">
                                                "state"
                                            </code>
                                            <span class="hud-description">"global"</span>
                                        } else {
                                            <code class="font-mono text-xs text-foreground">
                                                "viewer"
                                            </code>
                                            <code class="font-mono text-xs text-muted-foreground">
                                                (entry.scope)
                                            </code>
                                        }
                                    </div>
                                    <pre
                                        class="overflow-x-auto rounded-sm border border-border bg-black/70 p-2.5 font-mono text-xs leading-relaxed text-foreground"
                                    >
                                        <code>(entry.data)</code>
                                    </pre>
                                </div>
                            }
                        </div>
                    </div>
                }
            }
        </div>
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtmp_core::chat::automations::{AutomationDefinition, InternalEvent};
    use rtmp_core::chat::{EnqueueOutcome, IncomingChatMessage, Source};
    use rtmp_core::config::ConfigHandle;
    use rtmp_core::metrics::Metrics;
    use serde_json::json;
    use std::future::poll_fn;
    use std::pin::{Pin, pin};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::task::{Context, Poll, Waker};
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    async fn test_app_handle(prefix: &str) -> (AppHandle, std::path::PathBuf) {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rtmp-event-memory-test-{prefix}-{}-{unique}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("config.sqlite3");
        let (config, _cfg) = ConfigHandle::open(&db_path).await.unwrap();
        let metrics = Arc::new(Metrics::default());
        let app = AppHandle::new(metrics, config, reqwest::Client::new(), 1935)
            .await
            .unwrap();
        (app, dir)
    }

    fn assert_no_swap_triggered<V: View>(mut view: Pin<&mut V>, app: &AppHandle) {
        let before = app.chat.automation_memory_queries();
        let noop_waker = Waker::noop();
        let mut noop_cx = Context::from_waker(noop_waker);
        match view.as_mut().poll_swap(&mut noop_cx) {
            Poll::Pending => {
                assert_eq!(
                    app.chat.automation_memory_queries(),
                    before,
                    "unexpected memory query triggered on unrelated change"
                );
            }
            Poll::Ready(other) => {
                panic!("expected no swap on unrelated change, got {other:?}");
            }
        }
    }

    #[tokio::test]
    async fn closed_inspector_avoids_queries_and_reopen_sees_updates() {
        let (app, dir) = test_app_handle("closed").await;
        app.chat
            .save_automation(
                None,
                AutomationDefinition {
                    name: "Counter".to_owned(),
                    trigger: AutomationTrigger::Internal,
                    pattern: "type == 'test.bump'".to_owned(),
                    script: "state.marker = event.marker;".to_owned(),
                    enabled: true,
                    consume: false,
                },
            )
            .await
            .unwrap();

        let cx = Cx::new().with(app.clone());
        let mut closed = pin!(memory_inspector_view(&cx, false, true).unwrap());
        let first = poll_fn(|wcx| closed.as_mut().poll_first(wcx))
            .await
            .unwrap();
        assert!(!first.live, "closed inspector must not stay connected");
        assert!(first.content.render(&cx).is_empty());
        assert_eq!(app.chat.automation_memory_queries(), 0);

        // Unrelated chat messages and memory mutations while closed must not trigger queries.
        for i in 0..5 {
            let outcome = app
                .chat
                .enqueue(IncomingChatMessage {
                    source: Source::Twitch,
                    external_id: format!("closed-msg-{i}"),
                    author: "Viewer".to_owned(),
                    user_id: Some("u1".to_owned()),
                    text: format!("hello {i}"),
                    parts: Vec::new(),
                    avatar_url: None,
                    sent_at: None,
                })
                .await
                .unwrap();
            assert_eq!(outcome, EnqueueOutcome::Accepted);
        }
        assert!(
            app.chat
                .process_internal_event(InternalEvent::new(
                    "test.bump",
                    "bump-while-closed",
                    json!({ "marker": "written-while-closed" }),
                ))
                .await
                .unwrap()
        );
        assert_eq!(app.chat.automation_memory_queries(), 0);

        // Reopening loads current memory including updates made while closed.
        let mut reopened = pin!(memory_inspector_view(&cx, true, true).unwrap());
        let reopened_first = poll_fn(|wcx| reopened.as_mut().poll_first(wcx))
            .await
            .unwrap();
        assert!(reopened_first.live);
        assert_eq!(app.chat.automation_memory_queries(), 1);
        let html = reopened_first.content.render(&cx);
        assert!(html.contains("Counter"));
        assert!(html.contains("written-while-closed"));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn open_inspector_preserves_empty_state_grouping_and_ordering() {
        let (app, dir) = test_app_handle("ordering").await;
        let cx = Cx::new().with(app.clone());

        // Empty state when no memory exists.
        let mut empty_view = pin!(memory_inspector_view(&cx, true, false).unwrap());
        let empty_first = poll_fn(|wcx| empty_view.as_mut().poll_first(wcx))
            .await
            .unwrap();
        assert!(
            empty_first
                .content
                .render(&cx)
                .contains("No persistent state stored yet.")
        );

        // Create two automations and seed global + viewer scopes out of order.
        app.chat
            .save_automation(
                None,
                AutomationDefinition {
                    name: "First Rule".to_owned(),
                    trigger: AutomationTrigger::Internal,
                    pattern: "type == 'first'".to_owned(),
                    script: "state.v = 1;".to_owned(),
                    enabled: true,
                    consume: false,
                },
            )
            .await
            .unwrap();
        app.chat
            .save_automation(
                None,
                AutomationDefinition {
                    name: "Second Rule".to_owned(),
                    trigger: AutomationTrigger::Webhook,
                    pattern: "type == 'second'".to_owned(),
                    script: "state.v = 2;".to_owned(),
                    enabled: true,
                    consume: false,
                },
            )
            .await
            .unwrap();

        let snapshot = app.chat.automations().await.unwrap();
        let first_id = snapshot.automations[0].id;
        let second_id = snapshot.automations[1].id;

        let mut db = app.config.database().clone();
        toasty::sql::statement(
            "INSERT INTO chat_automation_data (automation_id, scope, data) VALUES \
             (?1, 'twitch:zeta', '{\"n\":2}'), \
             (?1, 'twitch:alpha', '{\"n\":1}'), \
             (?1, 'global', '{\"n\":0}'), \
             (?2, 'twitch:only', '{\"n\":9}')",
        )
        .bind(first_id)
        .bind(second_id)
        .exec(&mut db)
        .await
        .unwrap();

        let mut populated = pin!(memory_inspector_view(&cx, true, false).unwrap());
        let html = poll_fn(|wcx| populated.as_mut().poll_first(wcx))
            .await
            .unwrap()
            .content
            .render(&cx);

        let first_pos = html.find("First Rule").unwrap();
        let second_pos = html.find("Second Rule").unwrap();
        assert!(first_pos < second_pos, "groups must stay in ID order");

        let global_pos = html.find("data-memory-scope=\"global\"").unwrap();
        let alpha_pos = html.find("data-memory-scope=\"twitch:alpha\"").unwrap();
        let zeta_pos = html.find("data-memory-scope=\"twitch:zeta\"").unwrap();
        assert!(global_pos < alpha_pos, "global scope must come first");
        assert!(alpha_pos < zeta_pos, "viewer scopes must be sorted");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn open_inspector_refreshes_only_on_relevant_changes() {
        let (app, dir) = test_app_handle("relevant").await;

        // Rule 1: mutates state when event.write == true, no-op when false.
        app.chat
            .save_automation(
                None,
                AutomationDefinition {
                    name: "Tracked Rule".to_owned(),
                    trigger: AutomationTrigger::Internal,
                    pattern: "type == 'tracked'".to_owned(),
                    script: "if event.write { state.step = event.step; }".to_owned(),
                    enabled: true,
                    consume: false,
                },
            )
            .await
            .unwrap();
        // Rule 2: has no stored memory.
        app.chat
            .save_automation(
                None,
                AutomationDefinition {
                    name: "Stateless Rule".to_owned(),
                    trigger: AutomationTrigger::Internal,
                    pattern: "type == 'stateless'".to_owned(),
                    script: "let x = 1;".to_owned(),
                    enabled: true,
                    consume: false,
                },
            )
            .await
            .unwrap();

        let snapshot = app.chat.automations().await.unwrap();
        let tracked_id = snapshot.automations[0].id;
        let stateless_id = snapshot.automations[1].id;

        // Seed initial memory on Tracked Rule.
        assert!(
            app.chat
                .process_internal_event(InternalEvent::new(
                    "tracked",
                    "init-1",
                    json!({ "write": true, "step": "initial" }),
                ))
                .await
                .unwrap()
        );

        let cx = Cx::new().with(app.clone());
        let mut view = pin!(memory_inspector_view(&cx, true, true).unwrap());
        let first = poll_fn(|wcx| view.as_mut().poll_first(wcx)).await.unwrap();
        assert!(first.live);
        assert!(first.content.render(&cx).contains("initial"));
        let queries_after_open = app.chat.automation_memory_queries();

        // 1. Unrelated chat message -> no refresh.
        app.chat
            .enqueue(IncomingChatMessage {
                source: Source::Twitch,
                external_id: "unrelated-1".to_owned(),
                author: "Viewer".to_owned(),
                user_id: Some("u1".to_owned()),
                text: "just chatting".to_owned(),
                parts: Vec::new(),
                avatar_url: None,
                sent_at: None,
            })
            .await
            .unwrap();
        assert_no_swap_triggered(view.as_mut(), &app);

        // 2. Running an automation that does not change stored memory -> no refresh.
        assert!(
            app.chat
                .process_internal_event(InternalEvent::new(
                    "tracked",
                    "noop-1",
                    json!({ "write": false, "step": "ignored" }),
                ))
                .await
                .unwrap()
        );
        assert_no_swap_triggered(view.as_mut(), &app);

        // 3. Toggling enabled -> no refresh.
        app.chat.toggle_automation(tracked_id, false).await.unwrap();
        app.chat.toggle_automation(tracked_id, true).await.unwrap();
        assert_no_swap_triggered(view.as_mut(), &app);

        // 4. Editing script without changing name or trigger -> no refresh.
        app.chat
            .save_automation(
                Some(tracked_id),
                AutomationDefinition {
                    name: "Tracked Rule".to_owned(),
                    trigger: AutomationTrigger::Internal,
                    pattern: "type == 'tracked'".to_owned(),
                    script: "if event.write { state.step = event.step; } // comment".to_owned(),
                    enabled: true,
                    consume: false,
                },
            )
            .await
            .unwrap();
        assert_no_swap_triggered(view.as_mut(), &app);

        // 5. Creating a new rule or renaming/deleting a stateless rule -> no refresh.
        app.chat
            .save_automation(
                Some(stateless_id),
                AutomationDefinition {
                    name: "Stateless Renamed".to_owned(),
                    trigger: AutomationTrigger::Webhook,
                    pattern: "type == 'stateless'".to_owned(),
                    script: "let x = 1;".to_owned(),
                    enabled: true,
                    consume: false,
                },
            )
            .await
            .unwrap();
        app.chat.delete_automation(stateless_id).await.unwrap();
        assert_no_swap_triggered(view.as_mut(), &app);
        assert_eq!(app.chat.automation_memory_queries(), queries_after_open);

        // 6. Mutating displayed memory -> triggers refresh.
        assert!(
            app.chat
                .process_internal_event(InternalEvent::new(
                    "tracked",
                    "write-2",
                    json!({ "write": true, "step": "mutated-step" }),
                ))
                .await
                .unwrap()
        );
        let swap = poll_fn(|wcx| view.as_mut().poll_swap(wcx))
            .await
            .unwrap()
            .expect("memory mutation triggers swap");
        assert!(swap.replacement.render(&cx).contains("mutated-step"));

        // 7. Renaming displayed rule -> triggers refresh.
        app.chat
            .save_automation(
                Some(tracked_id),
                AutomationDefinition {
                    name: "Renamed Tracked Rule".to_owned(),
                    trigger: AutomationTrigger::Internal,
                    pattern: "type == 'tracked'".to_owned(),
                    script: "if event.write { state.step = event.step; }".to_owned(),
                    enabled: true,
                    consume: false,
                },
            )
            .await
            .unwrap();
        let swap = poll_fn(|wcx| view.as_mut().poll_swap(wcx))
            .await
            .unwrap()
            .expect("renaming displayed rule triggers swap");
        assert!(
            swap.replacement
                .render(&cx)
                .contains("Renamed Tracked Rule")
        );

        // 8. Changing displayed rule trigger -> triggers refresh.
        app.chat
            .save_automation(
                Some(tracked_id),
                AutomationDefinition {
                    name: "Renamed Tracked Rule".to_owned(),
                    trigger: AutomationTrigger::Webhook,
                    pattern: "type == 'tracked'".to_owned(),
                    script: "if event.write { state.step = event.step; }".to_owned(),
                    enabled: true,
                    consume: false,
                },
            )
            .await
            .unwrap();
        let swap = poll_fn(|wcx| view.as_mut().poll_swap(wcx))
            .await
            .unwrap()
            .expect("changing displayed rule trigger triggers swap");
        assert!(swap.replacement.render(&cx).contains("webhook"));

        // 9. Deleting displayed rule -> triggers refresh to empty state.
        app.chat.delete_automation(tracked_id).await.unwrap();
        let swap = poll_fn(|wcx| view.as_mut().poll_swap(wcx))
            .await
            .unwrap()
            .expect("deleting displayed rule triggers swap");
        assert!(
            swap.replacement
                .render(&cx)
                .contains("No persistent state stored yet.")
        );

        let _ = std::fs::remove_dir_all(dir);
    }
}
