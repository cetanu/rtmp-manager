use crate::web::components::{chat_automations::automation_log, webhook_audit::webhook_audit};
use rtmp_core::log_buffer;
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

#[shard]
async fn system_log_stream(cx: &Cx) -> Result<impl View> {
    Ok(live! {
        let logs = log_buffer::global().map_err(topcoat::Error::from_anyhow)?;
        let mut changed = logs.subscribe();
        loop {
            let entries = logs.snapshot();
            let token = emit! {
                <div
                    role="log"
                    aria-live="polite"
                    class="hud-scanlines min-h-0 flex-1 overflow-auto bg-black/80 p-4 font-mono text-xs leading-5 text-signal/80"
                >
                    <div>
                        if entries.is_empty() {
                            <div class="text-muted-foreground">
                                "// Waiting for log entries…"
                            </div>
                        }
                        for entry in entries {
                            <div
                                class=(match entry.level.as_str() {
                                    "ERROR" => "text-red-400",
                                    "WARN" => "text-amber-300",
                                    _ => "text-emerald-200/80",
                                })
                            >
                                (format!(
                                    "{} {:5} {} — {}",
                                    rtmp_core::util::format_time_compact(entry.timestamp_ms),
                                    entry.level,
                                    entry.target,
                                    entry.message,
                                ))
                            </div>
                        }
                    </div>
                </div>
            }?;
            if !connected(cx) {
                break Ok(token);
            }
            match changed.recv().await {
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break Ok(token),
            }
        }
    })
}
