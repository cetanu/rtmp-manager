use crate::web::components::ui::button::{ButtonSize, ButtonVariant, button_variants};
use rtmp_core::server::state::AppHandle;
use rtmp_core::webhook_audit::WebhookOutcome;
use topcoat::{
    Result,
    context::{Cx, context},
    runtime::{connected, shard, signal},
    view::{View, component, element_id, emit, live, view},
};

#[component]
pub async fn webhook_audit(cx: &Cx) -> Result<impl View> {
    Ok(view! {
        <section
            id="webhook-audit"
            class="mt-8 pb-4"
            aria-labelledby="webhook-audit-heading"
        >
            <div class="mb-2 flex items-center justify-between gap-4">
                <div>
                    <h2 id="webhook-audit-heading" class="text-base font-semibold">
                        "Webhook audit"
                    </h2>
                    <p class="text-xs text-muted-foreground">
                        "Latest 25 requests to /api/webhook, including rejected and ignored hits. Payloads are concealed by default."
                    </p>
                </div>
            </div>
            webhook_audit_table()
        </section>
    })
}

#[shard]
async fn webhook_audit_table(cx: &Cx) -> Result<impl View> {
    Ok(live! {
        let app: &AppHandle = context(cx);
        let mut changed = app.webhook_audit.subscribe();
        loop {
            let token = emit! { audit_entries() }?;
            if !connected(cx) || changed.changed().await.is_err() {
                break Ok(token);
            }
        }
    })
}

fn outcome_badge_class(outcome: WebhookOutcome) -> &'static str {
    match outcome {
        WebhookOutcome::Accepted => {
            "inline-flex items-center rounded border border-emerald-500/30 bg-emerald-500/10 px-2 py-0.5 font-mono text-[11px] font-medium text-emerald-300"
        }
        WebhookOutcome::Duplicate => {
            "inline-flex items-center rounded border border-amber-500/30 bg-amber-500/10 px-2 py-0.5 font-mono text-[11px] font-medium text-amber-200"
        }
        WebhookOutcome::Rejected => {
            "inline-flex items-center rounded border border-amber-500/40 bg-amber-500/15 px-2 py-0.5 font-mono text-[11px] font-medium text-amber-300"
        }
        WebhookOutcome::Error => {
            "inline-flex items-center rounded border border-red-500/40 bg-red-500/15 px-2 py-0.5 font-mono text-[11px] font-medium text-red-300"
        }
    }
}

fn format_payload(payload: &str, body_bytes: usize) -> (String, bool) {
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

#[component]
async fn audit_entries(cx: &Cx) -> Result<impl View> {
    let app: &AppHandle = context(cx);
    let entries = app.webhook_audit.snapshot();
    let inspect_btn = button_variants(ButtonVariant::Outline, ButtonSize::Md);
    let close_btn = button_variants(ButtonVariant::Outline, ButtonSize::Md);

    Ok(view! {
        <div class="hud-panel overflow-x-auto !gap-0">
            <table class="w-full text-left text-sm">
                <thead class="border-b border-border text-xs text-muted-foreground">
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
                                class="px-4 py-6 text-center text-muted-foreground"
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
                            let (payload_text, is_formatted_json) =
                                format_payload(&entry.payload, entry.body_bytes);
                            let is_truncated = entry.payload.len() < entry.body_bytes;
                            let payload_meta = match (
                                entry.body_bytes == 0,
                                is_formatted_json,
                                is_truncated,
                            ) {
                                (true, _, _) => "Empty",
                                (false, true, false) => "JSON · formatted",
                                (false, true, true) => "JSON · formatted · truncated",
                                (false, false, false) => "Raw",
                                (false, false, true) => "Raw · truncated",
                            };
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

                                            <div
                                                class="flex min-h-0 flex-1 flex-col gap-5 overflow-y-auto p-5"
                                            >
                                                if let Some(detail) = entry.detail {
                                                    <div
                                                        class="rounded-sm border border-border bg-black/30 px-3.5 py-2.5 text-sm text-muted-foreground"
                                                    >
                                                        (detail)
                                                    </div>
                                                }

                                                if !entry.headers.is_empty() {
                                                    <div class="flex flex-col gap-2">
                                                        <div
                                                            class="flex items-center justify-between gap-2"
                                                        >
                                                            <span class="hud-label">"Headers"</span>
                                                            <span
                                                                class="font-mono text-[11px] text-muted-foreground"
                                                            >
                                                                (format!("{} headers", entry.headers.len()))
                                                            </span>
                                                        </div>
                                                        <div class="hud-well max-h-56 overflow-y-auto">
                                                            <dl
                                                                class="divide-y divide-border font-mono text-[13px] leading-relaxed"
                                                            >
                                                                for (name, value) in &entry.headers {
                                                                    <div
                                                                        class="grid grid-cols-1 gap-x-4 gap-y-0.5 px-3.5 py-2 sm:grid-cols-[minmax(10rem,16rem)_1fr]"
                                                                    >
                                                                        <dt
                                                                            class="break-all text-muted-foreground"
                                                                        >
                                                                            (name)
                                                                        </dt>
                                                                        <dd
                                                                            class="break-all text-foreground"
                                                                        >
                                                                            (value)
                                                                        </dd>
                                                                    </div>
                                                                }
                                                            </dl>
                                                        </div>
                                                    </div>
                                                }

                                                <div class="flex flex-col gap-2">
                                                    <div
                                                        class="flex items-center justify-between gap-2"
                                                    >
                                                        <span class="hud-label">"Payload"</span>
                                                        <span
                                                            class="font-mono text-[11px] text-muted-foreground"
                                                        >
                                                            (payload_meta)
                                                        </span>
                                                    </div>
                                                    <div class="hud-well">
                                                        <pre
                                                            class="max-h-[52dvh] overflow-auto p-4 font-mono text-[13px] leading-6 whitespace-pre-wrap break-words text-foreground selection:bg-signal/30"
                                                        >
                                                            (payload_text)
                                                        </pre>
                                                    </div>
                                                </div>
                                            </div>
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
    use super::format_payload;

    #[test]
    fn formats_empty_body() {
        let (text, is_json) = format_payload("", 0);
        assert_eq!(text, "(empty body)");
        assert!(!is_json);
    }

    #[test]
    fn pretty_prints_valid_json() {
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
        let raw = "not valid json";
        let (text, is_json) = format_payload(raw, raw.len());
        assert!(!is_json);
        assert_eq!(text, raw);
    }
}
