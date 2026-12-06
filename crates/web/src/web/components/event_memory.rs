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
                    memory_modal_content()
                </div>
            </dialog>
        </div>
    })
}

#[shard]
async fn memory_modal_content(cx: &Cx) -> Result<impl View> {
    Ok(live! {
        let app: &AppHandle = context(cx);
        let mut changes = app.chat.subscribe_changes();
        loop {
            changes.borrow_and_update();
            let groups = app
                .chat
                .automation_memory()
                .await
                .map_err(topcoat::Error::from_anyhow)?;
            let token = emit! { memory_list(groups: groups) }?;
            if !connected(cx) || changes.changed().await.is_err() {
                break Ok(token);
            }
        }
    })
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
