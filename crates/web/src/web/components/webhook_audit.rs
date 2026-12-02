use crate::web::components::ui::floating::FloatingAlign;
use crate::web::components::ui::popover::{popover, popover_content, popover_trigger};
use rtmp_core::server::state::AppHandle;
use rtmp_core::webhook_audit::WebhookOutcome;
use topcoat::{
    Result,
    context::{Cx, context},
    runtime::{connected, shard},
    view::{View, attributes, component, element_id, emit, live, view},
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

#[component]
async fn audit_entries(cx: &Cx) -> Result<impl View> {
    let app: &AppHandle = context(cx);
    let entries = app.webhook_audit.snapshot();

    Ok(view! {
        <div class="overflow-x-auto rounded-xl border border-border bg-card shadow-sm">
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
                            let payload_id = element_id(cx);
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
                            let headers_text = entry
                                .headers
                                .iter()
                                .map(|(name, value)| format!("{name}: {value}"))
                                .collect::<Vec<_>>()
                                .join("\n");
                            let has_headers = !headers_text.is_empty();
                            let payload_text = if entry.body_bytes == 0 {
                                "(empty body)".to_owned()
                            } else {
                                entry.payload.clone()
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
                                    popover(
                                        popover_trigger(
                                            target: &payload_id,
                                            attrs: attributes! {
                                                class="inline-flex items-center gap-1.5 rounded border border-border bg-white/5 px-2.5 py-1 font-mono text-xs text-muted-foreground transition-colors hover:bg-white/10 hover:text-foreground"
                                            },
                                            "Inspect"
                                        )
                                        popover_content(
                                            id: &payload_id,
                                            align: FloatingAlign::End,
                                            attrs: attributes! { class="!w-[34rem] max-w-[92vw] p-4 text-xs" },
                                            <div class="flex flex-col gap-3">
                                                <div
                                                    class="flex items-center justify-between gap-2 border-b border-border pb-2"
                                                >
                                                    <span class="font-mono font-semibold text-foreground">
                                                        (format!(
                                                            "{} {} · {}",
                                                            entry.method,
                                                            entry.platform,
                                                            status_label,
                                                        ))
                                                    </span>
                                                    <span class="font-mono text-xs text-muted-foreground">
                                                        (format!("{} bytes", entry.body_bytes))
                                                    </span>
                                                </div>
                                                if let Some(detail) = entry.detail {
                                                    <div class="text-xs text-muted-foreground">(detail)</div>
                                                }
                                                if has_headers {
                                                    <div class="flex flex-col gap-1">
                                                        <span
                                                            class="font-mono text-[10px] uppercase tracking-wider text-muted-foreground"
                                                        >
                                                            "Headers"
                                                        </span>
                                                        <pre
                                                            class="max-h-40 overflow-auto rounded bg-black/50 p-2.5 font-mono text-[11px] whitespace-pre-wrap break-all text-slate-200/90"
                                                        >
                                                            (headers_text)
                                                        </pre>
                                                    </div>
                                                }
                                                <div class="flex flex-col gap-1">
                                                    <span
                                                        class="font-mono text-[10px] uppercase tracking-wider text-muted-foreground"
                                                    >
                                                        "Payload"
                                                    </span>
                                                    <pre
                                                        class="max-h-80 overflow-auto rounded bg-black/50 p-2.5 font-mono text-[11px] whitespace-pre-wrap break-all text-emerald-200/90 selection:bg-emerald-800"
                                                    >
                                                        (payload_text)
                                                    </pre>
                                                </div>
                                            </div>
                                        )
                                    )
                                </td>
                            </tr>
                        }
                    }
                </tbody>
            </table>
        </div>
    })
}
