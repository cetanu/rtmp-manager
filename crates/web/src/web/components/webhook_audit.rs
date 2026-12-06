use crate::web::components::ui::button::{ButtonSize, ButtonVariant, button_variants};
use rtmp_core::server::state::AppHandle;
use rtmp_core::webhook_audit::WebhookOutcome;
use std::sync::atomic::{AtomicU64, Ordering};
use topcoat::{
    Result,
    context::{Cx, context},
    runtime::{connected, shard, signal},
    view::{View, component, element_id, emit, live, view},
};

static FORMATTED_PAYLOAD_CALLS: AtomicU64 = AtomicU64::new(0);
static FORMATTED_PAYLOAD_BYTES: AtomicU64 = AtomicU64::new(0);

#[doc(hidden)]
pub fn formatted_payload_stats() -> (u64, u64) {
    (
        FORMATTED_PAYLOAD_CALLS.load(Ordering::Relaxed),
        FORMATTED_PAYLOAD_BYTES.load(Ordering::Relaxed),
    )
}

#[component]
pub async fn webhook_audit(cx: &Cx) -> Result<impl View> {
    Ok(view! {
        <section
            id="webhook-audit"
            class="flex min-h-0 flex-1 flex-col bg-black/80"
            aria-label="Webhooks received (last 25)"
        >
            webhook_audit_table()
        </section>
    })
}

#[shard]
async fn webhook_audit_table(cx: &Cx) -> Result<impl View> {
    Ok(webhook_audit_table_view(cx, connected(cx)))
}

#[doc(hidden)]
pub fn webhook_audit_table_view(cx: &Cx, stay_connected: bool) -> impl View {
    topcoat::view::internal::ScopeView::new(live! {
        let app: &AppHandle = context(cx);
        let mut changed = app.webhook_audit.subscribe();
        loop {
            let token = emit! { audit_entries() }?;
            if !stay_connected || changed.changed().await.is_err() {
                break Ok(token);
            }
        }
    })
}

fn outcome_badge_class(outcome: WebhookOutcome) -> &'static str {
    match outcome {
        WebhookOutcome::Accepted => {
            "inline-flex items-center rounded border border-emerald-500/30 bg-emerald-500/10 px-2 py-0.5 font-mono text-xs font-medium text-emerald-300"
        }
        WebhookOutcome::Duplicate => {
            "inline-flex items-center rounded border border-amber-500/30 bg-amber-500/10 px-2 py-0.5 font-mono text-xs font-medium text-amber-200"
        }
        WebhookOutcome::Rejected => {
            "inline-flex items-center rounded border border-amber-500/40 bg-amber-500/15 px-2 py-0.5 font-mono text-xs font-medium text-amber-300"
        }
        WebhookOutcome::Error => {
            "inline-flex items-center rounded border border-red-500/40 bg-red-500/15 px-2 py-0.5 font-mono text-xs font-medium text-red-300"
        }
    }
}

fn format_payload(payload: &str, body_bytes: usize) -> (String, bool) {
    FORMATTED_PAYLOAD_CALLS.fetch_add(1, Ordering::Relaxed);
    FORMATTED_PAYLOAD_BYTES.fetch_add(payload.len() as u64, Ordering::Relaxed);
    if body_bytes == 0 {
        return ("(empty body)".to_owned(), false);
    }
    match serde_json::from_str::<serde_json::Value>(payload) {
        Ok(value) => match serde_json::to_string_pretty(&value) {
            Ok(pretty) => (pretty, true),
            Err(_) => (payload.to_owned(), false),
        },
        Err(_) => (payload.to_owned(), false),
    }
}

#[shard]
async fn webhook_audit_details(cx: &Cx, entry_id: u64, open: bool) -> Result<impl View> {
    webhook_audit_detail_view(cx, entry_id, open)
}

#[doc(hidden)]
pub fn webhook_audit_detail_view(cx: &Cx, entry_id: u64, open: bool) -> Result<impl View> {
    let loaded = if open {
        let app: &AppHandle = context(cx);
        let entry = app.webhook_audit.get(entry_id);
        Some(entry.map(|entry| {
            let (payload_text, is_formatted_json) =
                format_payload(&entry.payload, entry.body_bytes);
            let is_truncated = entry.payload.len() < entry.body_bytes;
            let payload_meta = match (entry.body_bytes == 0, is_formatted_json, is_truncated) {
                (true, _, _) => "Empty",
                (false, true, false) => "JSON · formatted",
                (false, true, true) => "JSON · formatted · truncated",
                (false, false, false) => "Raw",
                (false, false, true) => "Raw · truncated",
            };
            (entry, payload_text, payload_meta)
        }))
    } else {
        None
    };

    Ok(view! {
        if let Some(entry_state) = loaded {
            <div class="flex min-h-0 flex-1 flex-col gap-5 overflow-y-auto p-5">
                if let Some((entry, payload_text, payload_meta)) = entry_state {
                    if let Some(detail) = &entry.detail {
                        <div
                            class="rounded-sm border border-border bg-black/30 px-3.5 py-2.5 text-sm text-muted-foreground"
                        >
                            (detail)
                        </div>
                    }

                    if !entry.headers.is_empty() {
                        <div class="flex flex-col gap-2">
                            <div class="flex items-center justify-between gap-2">
                                <span class="hud-label">"Headers"</span>
                                <span class="font-mono text-xs text-muted-foreground">
                                    (format!("{} headers", entry.headers.len()))
                                </span>
                            </div>
                            <div class="hud-well max-h-56 overflow-y-auto">
                                <dl
                                    class="divide-y divide-border font-mono text-sm leading-relaxed"
                                >
                                    for (name, value) in &entry.headers {
                                        <div
                                            class="grid grid-cols-1 gap-x-4 gap-y-0.5 px-3.5 py-2 sm:grid-cols-[minmax(10rem,16rem)_1fr]"
                                        >
                                            <dt class="break-all text-muted-foreground">(name)</dt>
                                            <dd class="break-all text-foreground">(value)</dd>
                                        </div>
                                    }
                                </dl>
                            </div>
                        </div>
                    }

                    <div class="flex flex-col gap-2">
                        <div class="flex items-center justify-between gap-2">
                            <span class="hud-label">"Payload"</span>
                            <span class="font-mono text-xs text-muted-foreground">
                                (payload_meta)
                            </span>
                        </div>
                        <div class="hud-well">
                            <pre
                                class="max-h-[52dvh] overflow-auto p-4 font-mono text-sm leading-6 whitespace-pre-wrap break-words text-foreground selection:bg-signal/30"
                            >
                                (payload_text)
                            </pre>
                        </div>
                    </div>
                } else {
                    <div
                        class="rounded-sm border border-border bg-black/30 px-3.5 py-2.5 text-sm text-muted-foreground"
                    >
                        "This webhook entry is no longer available because it was evicted from the recent audit buffer."
                    </div>
                }
            </div>
        }
    })
}

#[component]
async fn audit_entries(cx: &Cx) -> Result<impl View> {
    let app: &AppHandle = context(cx);
    let entries = app.webhook_audit.summaries();
    let inspect_btn = button_variants(ButtonVariant::Outline, ButtonSize::Md);
    let close_btn = button_variants(ButtonVariant::Outline, ButtonSize::Md);

    Ok(view! {
        <div class="min-h-0 flex-1 overflow-auto">
            <table class="w-full text-left text-xs">
                <thead
                    class="hud-label sticky top-0 border-b border-border bg-panel/95 backdrop-blur"
                >
                    <tr>
                        <th class="px-4 py-3 font-medium">"Received"</th>
                        <th class="px-4 py-3 font-medium">"Method"</th>
                        <th class="px-4 py-3 font-medium">"Platform"</th>
                        <th class="px-4 py-3 font-medium">"Status"</th>
                        <th class="px-4 py-3 font-medium">"Details"</th>
                        <th class="px-4 py-3 font-medium">"Size"</th>
                        <th class="px-4 py-3 font-medium">"Inspect"</th>
                    </tr>
                </thead>
                <tbody class="divide-y divide-border">
                    if entries.is_empty() {
                        <tr>
                            <td
                                colspan="7"
                                class="hud-description px-4 py-6 text-center"
                            >
                                "No webhooks received since startup."
                            </td>
                        </tr>
                    } else {
                        #[key(entry.id)]
                        for entry in entries {
                            let opened = signal(cx, || false);
                            let dialog_id = element_id(cx);
                            let title_id = element_id(cx);
                            let status_label = format!(
                                "{} {}",
                                entry.status_code,
                                entry.outcome.label(),
                            );
                            let badge_class = outcome_badge_class(entry.outcome);
                            let detail_text = entry
                                .detail
                                .clone()
                                .unwrap_or_else(|| "—".into());
                            let size_and_type = match &entry.content_type {
                                Some(ct) if !ct.is_empty() => {
                                    format!("{} bytes · {ct}", entry.body_bytes)
                                }
                                _ => format!("{} bytes", entry.body_bytes),
                            };
                            <tr>
                                <td class="whitespace-nowrap px-4 py-3 font-mono text-xs">
                                    if let Some(dt) = rtmp_core::util::to_localized_datetime(
                                        entry.timestamp_ms,
                                    ) {
                                        (dt)
                                    } else {
                                        (entry.timestamp_ms.to_string())
                                    }
                                </td>
                                <td
                                    class="whitespace-nowrap px-4 py-3 font-mono text-xs text-muted-foreground"
                                >
                                    (&entry.method)
                                </td>
                                <td class="whitespace-nowrap px-4 py-3 font-medium">
                                    (&entry.platform)
                                </td>
                                <td class="whitespace-nowrap px-4 py-3">
                                    <span class=(badge_class)>(&status_label)</span>
                                </td>
                                <td
                                    class="max-w-xs truncate px-4 py-3 text-xs text-muted-foreground"
                                    title=(&detail_text)
                                >
                                    (&detail_text)
                                </td>
                                <td class="whitespace-nowrap px-4 py-3 font-mono text-xs">
                                    (format!("{} B", entry.body_bytes))
                                </td>
                                <td class="px-4 py-3">
                                    <button
                                        type="button"
                                        class=(inspect_btn.clone())
                                        commandfor=(&dialog_id)
                                        command="show-modal"
                                        aria-haspopup="dialog"
                                    >
                                        "Inspect"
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
                                        class="fixed inset-0 m-auto max-h-[88dvh] w-[calc(100%-2rem)] max-w-4xl overflow-hidden rounded-sm border border-border bg-panel p-0 text-foreground shadow-sm backdrop:bg-black/75 backdrop:backdrop-blur-xs"
                                    >
                                        <div class="flex max-h-[88dvh] flex-col">
                                            <div
                                                class="flex flex-wrap items-start justify-between gap-4 border-b border-border bg-black/30 px-5 py-4"
                                            >
                                                <div class="flex min-w-0 flex-col gap-1.5">
                                                    <span class="hud-label">"Webhook request"</span>
                                                    <div class="flex flex-wrap items-center gap-2.5">
                                                        <h3
                                                            id=(&title_id)
                                                            class="font-mono text-sm font-semibold text-foreground"
                                                        >
                                                            (format!("{} {}", entry.method, entry.platform))
                                                        </h3>
                                                        <span class=(badge_class)>(&status_label)</span>
                                                    </div>
                                                    <div
                                                        class="flex flex-wrap items-center gap-x-3 gap-y-1 font-mono text-xs text-muted-foreground"
                                                    >
                                                        <span>
                                                            if let Some(dt) = rtmp_core::util::to_localized_datetime(
                                                                entry.timestamp_ms,
                                                            ) {
                                                                (dt)
                                                            } else {
                                                                (entry.timestamp_ms.to_string())
                                                            }
                                                        </span>
                                                        <span>"·"</span>
                                                        <span class="break-all">(&size_and_type)</span>
                                                    </div>
                                                </div>
                                                <button
                                                    type="button"
                                                    class=(close_btn.clone())
                                                    commandfor=(&dialog_id)
                                                    command="close"
                                                >
                                                    "Close"
                                                </button>
                                            </div>

                                            webhook_audit_details(
                                                entry_id: entry.id,
                                                open: $(opened.get())
                                            )
                                        </div>
                                    </dialog>
                                </td>
                            </tr>
                        }
                    }
                </tbody>
            </table>
        </div>
    })
}

#[cfg(test)]
mod tests {
    use super::{
        format_payload, formatted_payload_stats, webhook_audit_detail_view,
        webhook_audit_table_view,
    };
    use rtmp_core::config::ConfigHandle;
    use rtmp_core::metrics::Metrics;
    use rtmp_core::server::state::AppHandle;
    use rtmp_core::webhook_audit::{
        CAPACITY, MAX_PAYLOAD_BYTES, WebhookAuditRecord, WebhookOutcome,
    };
    use std::future::poll_fn;
    use std::path::PathBuf;
    use std::pin::pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    use topcoat::context::Cx;
    use topcoat::view::View;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);
    static STATS_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
        std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

    async fn test_app_handle(prefix: &str) -> (AppHandle, PathBuf) {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rtmp-webhook-audit-test-{prefix}-{}-{unique}-{seq}",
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

    #[test]
    fn formats_empty_body() {
        let _guard = STATS_LOCK.blocking_lock();
        let (text, is_json) = format_payload("", 0);
        assert_eq!(text, "(empty body)");
        assert!(!is_json);
    }

    #[test]
    fn pretty_prints_valid_json() {
        let _guard = STATS_LOCK.blocking_lock();
        let raw = r#"{"event":"chat.message","data":{"user":"alice","count":2}}"#;
        let (text, is_json) = format_payload(raw, raw.len());
        assert!(is_json);
        assert_eq!(
            text,
            "{\n  \"data\": {\n    \"count\": 2,\n    \"user\": \"alice\"\n  },\n  \"event\": \"chat.message\"\n}"
        );
    }

    #[test]
    fn preserves_non_json_payloads() {
        let _guard = STATS_LOCK.blocking_lock();
        let raw = "not valid json";
        let (text, is_json) = format_payload(raw, raw.len());
        assert!(!is_json);
        assert_eq!(text, raw);
    }

    #[tokio::test]
    async fn closed_table_updates_skip_payload_parsing_and_preserve_order() {
        let _guard = STATS_LOCK.lock().await;
        let (app, dir) = test_app_handle("closed-table").await;
        let headers = vec![("Authorization".to_owned(), "Bearer top-secret".to_owned())];
        for idx in 0..CAPACITY {
            let detail = format!("Entry #{idx}");
            let body = format!(r#"{{"secret_marker":"payload-{idx}"}}"#);
            app.webhook_audit.record(WebhookAuditRecord {
                method: "POST",
                platform: "kick",
                outcome: WebhookOutcome::Accepted,
                status_code: 200,
                detail: Some(&detail),
                content_type: Some("application/json"),
                headers: &headers,
                body: body.as_bytes(),
            });
        }

        let cx = Cx::new().with(app.clone());
        let (calls_before, bytes_before) = formatted_payload_stats();
        let mut table = pin!(webhook_audit_table_view(&cx, true));
        let first = poll_fn(|wcx| table.as_mut().poll_first(wcx)).await.unwrap();
        assert!(first.live);
        let initial_html = first.content.render(&cx);

        // Newest-first ordering and byte counts are preserved, without payload/header bodies.
        let pos_newest = initial_html.find("Entry #24").unwrap();
        let pos_oldest = initial_html.find("Entry #0").unwrap();
        assert!(pos_newest < pos_oldest);
        assert!(!initial_html.contains("secret_marker"));
        assert!(!initial_html.contains("top-secret"));

        // Appending another entry updates the table without parsing any historical or new payloads.
        let new_body = r#"{"secret_marker":"payload-25"}"#;
        app.webhook_audit.record(WebhookAuditRecord {
            method: "POST",
            platform: "kick",
            outcome: WebhookOutcome::Accepted,
            status_code: 200,
            detail: Some("Entry #25"),
            content_type: Some("application/json"),
            headers: &headers,
            body: new_body.as_bytes(),
        });

        let swap = poll_fn(|wcx| table.as_mut().poll_swap(wcx))
            .await
            .unwrap()
            .expect("table receives swap on new webhook");
        let updated_html = swap.replacement.render(&cx);
        assert!(updated_html.contains("Entry #25"));
        assert!(!updated_html.contains("Entry #0"));
        assert!(updated_html.contains(&format!("{} B", new_body.len())));
        assert!(!updated_html.contains("secret_marker"));

        let (calls_after, bytes_after) = formatted_payload_stats();
        assert_eq!(calls_after, calls_before);
        assert_eq!(bytes_after, bytes_before);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn inspect_detail_view_formats_only_selected_entry_and_handles_modes() {
        let _guard = STATS_LOCK.lock().await;
        let (app, dir) = test_app_handle("inspect-modes").await;
        let headers = vec![
            ("X-Custom".to_owned(), "value-1".to_owned()),
            ("Authorization".to_owned(), "Bearer secret-token".to_owned()),
        ];

        // 1. Valid JSON entry
        let json_body = r#"{"event":"follow","count":7}"#;
        app.webhook_audit.record(WebhookAuditRecord {
            method: "POST",
            platform: "kick",
            outcome: WebhookOutcome::Accepted,
            status_code: 200,
            detail: Some("JSON webhook"),
            content_type: Some("application/json"),
            headers: &headers,
            body: json_body.as_bytes(),
        });
        let json_id = app.webhook_audit.summaries()[0].id;

        // 2. Raw non-JSON entry
        let raw_body = "plain-raw-payload";
        app.webhook_audit.record(WebhookAuditRecord {
            method: "POST",
            platform: "x",
            outcome: WebhookOutcome::Rejected,
            status_code: 400,
            detail: Some("Raw webhook"),
            content_type: Some("text/plain"),
            headers: &[],
            body: raw_body.as_bytes(),
        });
        let raw_id = app.webhook_audit.summaries()[0].id;

        // 3. Empty body entry
        app.webhook_audit.record(WebhookAuditRecord {
            method: "GET",
            platform: "x",
            outcome: WebhookOutcome::Accepted,
            status_code: 200,
            detail: None,
            content_type: None,
            headers: &[],
            body: b"",
        });
        let empty_id = app.webhook_audit.summaries()[0].id;

        // 4. Truncated raw entry
        let oversized = vec![b'a'; MAX_PAYLOAD_BYTES + 100];
        app.webhook_audit.record(WebhookAuditRecord {
            method: "POST",
            platform: "x",
            outcome: WebhookOutcome::Accepted,
            status_code: 200,
            detail: Some("Oversized"),
            content_type: Some("text/plain"),
            headers: &[],
            body: &oversized,
        });
        let truncated_id = app.webhook_audit.summaries()[0].id;

        let cx = Cx::new().with(app.clone());

        // Closed detail view renders empty and parses nothing.
        let (calls_before, _) = formatted_payload_stats();
        let mut closed = pin!(webhook_audit_detail_view(&cx, json_id, false).unwrap());
        let closed_html = poll_fn(|wcx| closed.as_mut().poll_first(wcx))
            .await
            .unwrap()
            .content
            .render(&cx);
        assert!(closed_html.is_empty());
        assert_eq!(formatted_payload_stats().0, calls_before);

        // Open JSON detail view parses only this entry, redacts headers, and pretty-prints JSON.
        let (calls_before, bytes_before) = formatted_payload_stats();
        let mut open_json = pin!(webhook_audit_detail_view(&cx, json_id, true).unwrap());
        let json_html = poll_fn(|wcx| open_json.as_mut().poll_first(wcx))
            .await
            .unwrap()
            .content
            .render(&cx);
        assert!(json_html.contains("JSON · formatted"));
        assert!(json_html.contains("JSON webhook"));
        assert!(json_html.contains("[redacted]"));
        assert!(!json_html.contains("secret-token"));
        assert!(json_html.contains("x-custom"));
        assert!(json_html.contains("value-1"));
        assert!(json_html.contains("\"event\": \"follow\""));
        let (calls_after, bytes_after) = formatted_payload_stats();
        assert_eq!(calls_after - calls_before, 1);
        assert_eq!(bytes_after - bytes_before, json_body.len() as u64);

        // Raw non-JSON display
        let mut open_raw = pin!(webhook_audit_detail_view(&cx, raw_id, true).unwrap());
        let raw_html = poll_fn(|wcx| open_raw.as_mut().poll_first(wcx))
            .await
            .unwrap()
            .content
            .render(&cx);
        assert!(raw_html.contains("Raw"));
        assert!(raw_html.contains(raw_body));

        // Empty body display
        let mut open_empty = pin!(webhook_audit_detail_view(&cx, empty_id, true).unwrap());
        let empty_html = poll_fn(|wcx| open_empty.as_mut().poll_first(wcx))
            .await
            .unwrap()
            .content
            .render(&cx);
        assert!(empty_html.contains("Empty"));
        assert!(empty_html.contains("(empty body)"));

        // Truncated raw display
        let mut open_trunc = pin!(webhook_audit_detail_view(&cx, truncated_id, true).unwrap());
        let trunc_html = poll_fn(|wcx| open_trunc.as_mut().poll_first(wcx))
            .await
            .unwrap()
            .content
            .render(&cx);
        assert!(trunc_html.contains("Raw · truncated"));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn evicted_selection_renders_graceful_notice() {
        let _guard = STATS_LOCK.lock().await;
        let (app, dir) = test_app_handle("evicted").await;
        app.webhook_audit.record(WebhookAuditRecord {
            method: "POST",
            platform: "kick",
            outcome: WebhookOutcome::Accepted,
            status_code: 200,
            detail: Some("Will be evicted"),
            content_type: Some("application/json"),
            headers: &[],
            body: br#"{"old":true}"#,
        });
        let evicted_id = app.webhook_audit.summaries()[0].id;

        // Fill CAPACITY more entries to evict `evicted_id`.
        for idx in 0..CAPACITY {
            let body = format!(r#"{{"newer":{idx}}}"#);
            app.webhook_audit.record(WebhookAuditRecord {
                method: "POST",
                platform: "kick",
                outcome: WebhookOutcome::Accepted,
                status_code: 200,
                detail: Some("Newer"),
                content_type: Some("application/json"),
                headers: &[],
                body: body.as_bytes(),
            });
        }

        let cx = Cx::new().with(app.clone());
        let (calls_before, _) = formatted_payload_stats();
        let mut evicted_view = pin!(webhook_audit_detail_view(&cx, evicted_id, true).unwrap());
        let html = poll_fn(|wcx| evicted_view.as_mut().poll_first(wcx))
            .await
            .unwrap()
            .content
            .render(&cx);
        assert!(html.contains("evicted"));
        assert_eq!(formatted_payload_stats().0, calls_before);

        let _ = std::fs::remove_dir_all(dir);
    }
}
