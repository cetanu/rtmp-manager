use crate::web::components::event_memory::memory_panel;
use crate::web::components::event_variables::variables_panel;
use crate::web::components::ui::{
    button::{ButtonSize, ButtonVariant, button_variants},
    confirm_delete::confirm_delete,
    toggle_button::toggle_button,
};
use rtmp_core::chat::automations::{AutomationDefinition, AutomationTrigger, InternalEvent};
use rtmp_core::server::{preview::StreamState, state::AppHandle};
use topcoat::{
    Result,
    context::{Cx, context},
    runtime::{Event, Signal, connected, procedure, record, shard, signal},
    view::{View, attributes, class, component, element_id, emit, live, view},
};

#[record]
struct AutomationInput {
    id: Option<u64>,
    name: String,
    trigger: String,
    pattern: String,
    script: String,
    enabled: bool,
    consume: bool,
}

#[procedure]
async fn save_automation(cx: &Cx, input: AutomationInput) -> Result<String> {
    let AutomationInput {
        id,
        name,
        trigger,
        pattern,
        script,
        enabled,
        consume,
    } = input;
    let trigger = match AutomationTrigger::parse(&trigger) {
        Ok(trigger) => trigger,
        Err(error) => return Ok(error.to_string()),
    };
    let app: &AppHandle = context(cx);
    Ok(app
        .chat
        .save_automation(
            id,
            AutomationDefinition {
                name,
                trigger,
                pattern,
                script,
                enabled,
                consume,
            },
        )
        .await
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default())
}

#[procedure]
async fn test_automation(
    cx: &Cx,
    trigger: String,
    pattern: String,
    script: String,
    text: String,
    send_outbound: bool,
) -> Result<String> {
    let trigger = match AutomationTrigger::parse(&trigger) {
        Ok(trigger) => trigger,
        Err(error) => return Ok(format!("Error: {error}")),
    };
    let app: &AppHandle = context(cx);
    let result = app
        .chat
        .test_automation(trigger, pattern, script, text, send_outbound)
        .await;
    Ok(match result {
        Ok(Some(draft)) => {
            let result = draft.result;
            let preview_status = match draft.preview {
                None => String::new(),
                Some(Ok(0)) => {
                    "\n\nNo alert queued (no overlay connected, duplicate media, or queue full)."
                        .to_owned()
                }
                Some(Ok(count)) => {
                    format!("\n\nTest alerts queued for {count} connected overlay(s).")
                }
                Some(Err(error)) => format!("\n\nOverlay preview error: {error}"),
            };
            let outbound_status = if draft.outbound_preview.is_empty() {
                String::new()
            } else {
                let preview_json =
                    serde_json::to_string_pretty(&draft.outbound_preview).unwrap_or_default();
                let delivery = match draft.outbound_delivery {
                    None => "\n(Dry run. Turn on Webhooks to deliver requests on the next test.)"
                        .to_owned(),
                    Some(results) => {
                        let lines: Vec<String> = results
                            .iter()
                            .enumerate()
                            .map(|(idx, res)| match res {
                                Ok(()) => format!("  #{}: delivered", idx + 1),
                                Err(err) => format!("  #{}: failed ({err})", idx + 1),
                            })
                            .collect();
                        format!("\nDelivery results:\n{}", lines.join("\n"))
                    }
                };
                format!("\n\nOutbound requests: {preview_json}{delivery}")
            };
            let state_summary = match trigger {
                AutomationTrigger::Chat => format!(
                    "Global state: {}\nViewer state: {}",
                    serde_json::to_string_pretty(&result.state).unwrap_or_default(),
                    serde_json::to_string_pretty(&result.viewer).unwrap_or_default(),
                ),
                AutomationTrigger::Webhook | AutomationTrigger::Internal => format!(
                    "Global state: {}",
                    serde_json::to_string_pretty(&result.state).unwrap_or_default(),
                ),
            };
            format!(
                "Output: {}\n\n{}\n\nAlerts: {}{}{}",
                if result.output.is_empty() {
                    "(no output)"
                } else {
                    &result.output
                },
                state_summary,
                serde_json::to_string(&result.alerts).unwrap_or_default(),
                preview_status,
                outbound_status,
            )
        }
        Ok(None) => "Not matched.".into(),
        Err(error) => format!("Error: {error}"),
    })
}

#[procedure]
async fn toggle_automation(cx: &Cx, id: u64, enabled: bool) -> Result<String> {
    let app: &AppHandle = context(cx);
    Ok(app
        .chat
        .toggle_automation(id, enabled)
        .await
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default())
}

#[procedure]
async fn delete_automation(cx: &Cx, id: u64) -> Result<String> {
    let app: &AppHandle = context(cx);
    Ok(app
        .chat
        .delete_automation(id)
        .await
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default())
}

#[component]
async fn automation_editor(
    cx: &Cx,
    id: Option<u64>,
    definition: AutomationDefinition,
    panel: Signal<String>,
    selection: String,
) -> Result<impl View> {
    let saved_enabled = definition.enabled;
    let editing = id.is_some();
    let title_id = element_id(cx);
    let name = signal(cx, || definition.name.clone());
    let trigger = signal(cx, || definition.trigger.as_str().to_owned());
    let pattern = signal(cx, || definition.pattern.clone());
    let script = signal(cx, || definition.script.clone());
    let enabled = signal(cx, || definition.enabled);
    let consume = signal(cx, || definition.consume);
    let pending = signal(cx, || false);
    let error = signal(cx, String::new);
    let test_text = signal(cx, String::new);
    let internal_test_placeholder = InternalEvent::DEFAULT_TEST_PAYLOAD;
    let send_outbound = signal(cx, || false);
    let test_result = signal(cx, String::new);
    let testing = signal(cx, || false);
    let outline = button_variants(ButtonVariant::Outline, ButtonSize::Md);
    let primary = button_variants(ButtonVariant::Primary, ButtonSize::Md);
    let example_chat_script = rtmp_core::chat::automations::runtime::EXAMPLE_SCRIPT;
    let example_webhook_script = rtmp_core::chat::automations::runtime::EXAMPLE_WEBHOOK_SCRIPT;
    let example_internal_script = rtmp_core::chat::automations::runtime::EXAMPLE_INTERNAL_SCRIPT;
    Ok(view! {
        <section
            data-handler-editor=""
            aria-labelledby=(&title_id)
            class="hud-panel gap-4 p-4"
        >
            <div class="flex min-w-0 flex-col gap-4">
                <div class="flex flex-wrap items-center justify-between gap-2">
                    <h2 id=(&title_id) class="hud-label font-semibold text-foreground">
                        (if editing { "Edit handler" } else { "New handler" })
                    </h2>
                    <a class="text-sm underline lg:hidden" href="#scripting-reference">
                        "Scripting reference"
                    </a>
                </div>
                <label class="flex flex-col gap-1 text-sm">
                    <span class="hud-label">"Name"</span>
                    <input
                        aria-label="Handler name"
                        class="rounded-md border border-border bg-background p-2"
                        maxlength="80"
                        value=(definition.name.clone())
                        :value=$(name.get())
                        @input=$(move |event: Event| name.set(event.target.value))
                    />
                </label>
                <label class="flex flex-col gap-1 text-sm">
                    <span class="hud-label">"Trigger"</span>
                    <select
                        aria-label="Handler trigger"
                        class="rounded-md border border-border bg-background p-2"
                        :value=$(trigger.get())
                        @change=$(move |event: Event| {
                            let next = event.target.value;
                            if !editing {
                                let current = script.get();
                                let is_default = if current == example_chat_script {
                                    true
                                } else if current == example_webhook_script {
                                    true
                                } else {
                                    current == example_internal_script
                                };
                                if is_default {
                                    if next == "webhook" {
                                        script.set(example_webhook_script.to_owned());
                                    } else if next == "internal" {
                                        script.set(example_internal_script.to_owned());
                                    } else {
                                        script.set(example_chat_script.to_owned());
                                    }
                                }
                            }
                            trigger.set(next);
                        })
                    >
                        <option
                            value="chat"
                            selected=(definition.trigger == AutomationTrigger::Chat)
                        >
                            "Chat message"
                        </option>
                        <option
                            value="webhook"
                            selected=(definition.trigger == AutomationTrigger::Webhook)
                        >
                            "Webhook"
                        </option>
                        <option
                            value="internal"
                            selected=(definition.trigger == AutomationTrigger::Internal)
                        >
                            "Internal event"
                        </option>
                    </select>
                </label>
                <label class="flex flex-col gap-1 text-sm">
                    <span class="hud-label">
                        $(if trigger.get() == "chat" {
                            "Pattern"
                        } else {
                            "Expression (JMESPath)"
                        })
                    </span>
                    <input
                        aria-label="Message pattern"
                        class="rounded-md border border-border bg-background p-2 font-mono"
                        maxlength="1024"
                        :placeholder=$(if trigger.get() == "webhook" {
                            "event_type == 'channel.followed'"
                        } else if trigger.get() == "internal" {
                            "type == 'stream.started'"
                        } else {
                            "(?i)^example$"
                        })
                        placeholder="(?i)^example$"
                        value=(definition.pattern.clone())
                        :value=$(pattern.get())
                        @input=$(move |event: Event| pattern.set(event.target.value))
                    />
                </label>
                <rhai-script-editor
                    class="flex min-w-0 flex-col gap-2"
                    data-editor-src=(crate::web::RHAI_EDITOR_BUNDLE)
                >
                    <div
                        slot="toolbar"
                        class="flex flex-wrap items-center justify-between gap-2"
                    >
                        <span class="hud-label">"Script (Rhai)"</span>
                        <div class="flex flex-wrap items-center gap-3">
                            <label
                                data-rhai-vim-control=""
                                hidden="hidden"
                                class="inline-flex items-center gap-2 text-sm"
                            >
                                <input type="checkbox" class="accent-signal" />
                                "Vim mode"
                            </label>
                            <button
                                type="button"
                                data-media-toggle=""
                                aria-haspopup="dialog"
                                aria-controls="event-media-dialog"
                                class=(outline.clone())
                            >
                                "Insert media"
                            </button>
                        </div>
                    </div>
                    <textarea
                        aria-label="Rhai script"
                        data-handler-script=""
                        class="min-h-64 w-full rounded-md border border-border bg-background p-3 font-mono text-sm"
                        rows="12"
                        maxlength="16384"
                        spellcheck="false"
                        :value=$(script.get())
                        @input=$(move |event: Event| script.set(event.target.value))
                    >
                        (definition.script.clone())
                    </textarea>
                </rhai-script-editor>
                <div class="flex flex-col gap-3 rounded-md border border-border p-3">
                    <label class="flex flex-col gap-1 text-sm">
                        <input
                            class="rounded-md border border-border bg-background p-2"
                            :placeholder=$(if trigger.get() == "webhook" {
                                "Paste a sample webhook payload (JSON or text)"
                            } else if trigger.get() == "internal" {
                                internal_test_placeholder
                            } else {
                                "Type a sample chat message"
                            })
                            placeholder="Type a sample chat message"
                            maxlength="5000"
                            :value=$(test_text.get())
                            @input=$(move |event: Event| test_text.set(
                                    event.target.value,
                                ))
                        />
                    </label>
                    <div class="flex" role="group" aria-label="Test handler">
                        <button
                            type="button"
                            class=(class!(
                                outline.clone(),
                                "relative min-w-0 flex-1 rounded-r-none tracking-normal whitespace-normal focus-visible:z-10",
                            ))
                            :disabled=$(if testing.get() {
                                true
                            } else if trigger.get() == "internal" {
                                false
                            } else {
                                test_text.get().is_empty()
                            })
                            @click=$(async move |_event| {
                                testing.set(true);
                                test_result.set("Running…".to_owned());
                                test_result.set(
                                    test_automation(
                                        trigger.get(),
                                        pattern.get(),
                                        script.get(),
                                        test_text.get(),
                                        send_outbound.get(),
                                    ).await,
                                );
                                testing.set(false);
                            })
                        >
                            $(if trigger.get() == "webhook" {
                                "Send test webhook"
                            } else if trigger.get() == "internal" {
                                "Send test event"
                            } else {
                                "Send test message"
                            })
                        </button>
                        toggle_button(
                            checked: Some(false),
                            attrs: attributes! {
                                class="relative -ml-px shrink-0 rounded-l-none tracking-normal whitespace-nowrap focus-visible:z-10"
                                aria-label="Send outbound webhooks during test"
                                title="Deliver outbound webhooks during this test"
                                :aria-checked=$(if send_outbound.get() {
                                    "true"
                                } else {
                                    "false"
                                })
                                :data-checked=$(send_outbound.get())
                                :disabled=$(testing.get())
                                @click=$(move |_event: Event| send_outbound.set(
                                        !send_outbound.get(),
                                    ))
                            },
                            <span>
                                $(if send_outbound.get() {
                                    "Webhooks: On"
                                } else {
                                    "Webhooks: Off"
                                })
                            </span>
                        )
                    </div>
                    <pre
                        role="status"
                        class="max-h-64 overflow-auto whitespace-pre-wrap break-words text-sm"
                        :hidden=$(test_result.get().is_empty())
                    >
                        $(test_result.get())
                    </pre>
                </div>
                <div class="flex flex-wrap gap-5 text-sm">
                    if !editing {
                        <label class="hud-label flex items-center gap-2">
                            <input
                                type="checkbox"
                                aria-label="Handler enabled"
                                checked=(definition.enabled)
                                :checked=$(enabled.get())
                                @change=$(move |event: Event| enabled.set(
                                        event.target.checked,
                                    ))
                            />
                            "Enabled"
                        </label>
                    }
                    <label
                        class="hud-label flex items-center gap-2"
                        :hidden=$(trigger.get() != "chat")
                    >
                        <input
                            type="checkbox"
                            aria-label="Consume matched messages"
                            checked=(definition.consume)
                            :checked=$(consume.get())
                            @change=$(move |event: Event| consume.set(
                                    event.target.checked,
                                ))
                        />
                        "Hide messages after handling"
                    </label>
                </div>
                <div class="flex gap-2">
                    <button
                        type="button"
                        class=(primary)
                        :disabled=$(pending.get())
                        @click=$(async move |_event| {
                            pending.set(true);
                            let next_enabled = if editing {
                                saved_enabled
                            } else {
                                enabled.get()
                            };
                            error.set(
                                save_automation(
                                    AutomationInput {
                                        id,
                                        name: name.get(),
                                        trigger: trigger.get(),
                                        pattern: pattern.get(),
                                        script: script.get(),
                                        enabled: next_enabled,
                                        consume: consume.get(),
                                    },
                                ).await,
                            );
                            if error.get().is_empty() {
                                if panel.get() == selection {
                                    panel.set("".to_owned());
                                }
                            }
                            pending.set(false);
                        })
                    >
                        "Save"
                    </button>
                    <button
                        type="button"
                        class=(outline)
                        :disabled=$(pending.get())
                        @click=$(move |_event: Event| panel.set("".to_owned()))
                    >
                        "Cancel"
                    </button>
                </div>
                <p
                    role="alert"
                    class="text-xs text-destructive"
                    :hidden=$(error.get().is_empty())
                >
                    $(error.get())
                </p>
            </div>
        </section>
    })
}

#[component]
async fn automation_row(
    cx: &Cx,
    automation: rtmp_core::chat::automations::Automation,
    is_live: bool,
    panel: Signal<String>,
) -> Result<impl View> {
    let id = automation.id;
    let selection = id.to_string();
    let outline = button_variants(ButtonVariant::Outline, ButtonSize::Md);
    let enabled = automation.definition.enabled;
    let always_active = automation.definition.trigger == AutomationTrigger::Internal;
    let status = if !enabled {
        "Disabled"
    } else if always_active {
        "Enabled · always active"
    } else if is_live {
        "Enabled · live"
    } else {
        "Enabled · no active stream"
    };
    let pending = signal(cx, || false);
    let error = signal(cx, String::new);
    let handler_name = automation.definition.name.clone();
    let pattern_text = if automation.definition.pattern.is_empty() {
        "—".to_owned()
    } else {
        automation.definition.pattern.clone()
    };
    Ok(view! {
        <tr data-automation-id=(id.to_string())>
            <td class="w-px whitespace-nowrap py-3 pr-8 pl-4">
                <div class="inline-flex items-center gap-2.5">
                    <span
                        role="img"
                        aria-label=(status)
                        title=(status)
                        class=(if !enabled {
                            "hud-dot bg-live text-live"
                        } else if always_active || is_live {
                            "hud-dot bg-signal text-signal"
                        } else {
                            "hud-dot bg-warn text-warn"
                        })
                    ></span>
                    <span class="font-medium text-foreground">
                        (automation.definition.name.clone())
                    </span>
                </div>
                <p
                    role="alert"
                    class="mt-1 text-xs text-destructive"
                    :hidden=$(error.get().is_empty())
                >
                    $(error.get())
                </p>
            </td>
            <td class="w-px whitespace-nowrap py-3 pr-8 pl-4">
                <span
                    class="rounded border border-border bg-white/5 px-1.5 py-0.5 font-mono text-xs tracking-[0.12em] text-muted-foreground uppercase"
                >
                    (automation.definition.trigger.as_str())
                </span>
            </td>
            <td
                class="max-w-0 truncate px-4 py-3 font-mono text-xs text-muted-foreground"
                title=(&pattern_text)
            >
                (&pattern_text)
            </td>
            <td class="w-px whitespace-nowrap px-4 py-3">
                <div class="flex flex-nowrap items-center justify-end gap-2">
                    <button
                        type="button"
                        class=(outline)
                        aria-controls="events-workspace"
                        :aria-expanded=$(if panel.get() == selection {
                            "true"
                        } else {
                            "false"
                        })
                        @click=$(move |_event: Event| panel.set(selection.clone()))
                    >
                        "Edit"
                    </button>
                    toggle_button(
                        checked: Some(enabled),
                        attrs: attributes! {
                            aria-label=(format!("Toggle Enabled for {}", handler_name))
                            :disabled=$(pending.get())
                            @click=$(async move |_event: Event| {
                                pending.set(true);
                                error.set(toggle_automation(id, !enabled).await);
                                pending.set(false);
                            })
                        },
                        "Enabled"
                    )
                    <div
                        @click=$(async move |_event: Event| {
                            pending.set(true);
                            let next_error = delete_automation(id).await;
                            if !next_error.is_empty() {
                                error.set(next_error);
                                pending.set(false);
                            }
                        })
                    >
                        confirm_delete(
                            attrs: attributes! { type="button" :disabled=$(pending.get()) }
                        )
                    </div>
                </div>
            </td>
        </tr>
    })
}

#[component]
pub async fn chat_automations(cx: &Cx) -> Result<impl View> {
    let panel = signal(cx, String::new);
    let variables_revision = signal(cx, || false);
    let outline = button_variants(ButtonVariant::Outline, ButtonSize::Md);
    let app: &AppHandle = context(cx);
    let overlay_url = format!(
        "/overlay/alerts?key={}",
        app.config.get().web_auth.overlay_token
    );
    Ok(view! {
        <section
            id="chat-automations"
            class="flex min-w-0 flex-col gap-3 pb-4"
            aria-label="Handlers"
        >
            <div class="flex flex-wrap items-center gap-2">
                for (selection, label) in [
                    ("new", "New handler"),
                    ("variables", "Variables"),
                    ("memory", "Memory"),
                ] {
                    <button
                        type="button"
                        class=(outline.clone())
                        aria-controls="events-workspace"
                        :aria-expanded=$(if panel.get() == selection {
                            "true"
                        } else {
                            "false"
                        })
                        @click=$(move |_event: Event| {
                            if panel.get() == selection {
                                panel.set("".to_owned());
                            } else {
                                panel.set(selection.to_owned());
                            }
                        })
                    >
                        (label)
                    </button>
                }
                <button
                    type="button"
                    data-media-toggle=""
                    aria-haspopup="dialog"
                    aria-controls="event-media-dialog"
                    class=(outline.clone())
                >
                    "Media library"
                </button>
                <a
                    href=(overlay_url)
                    target="_blank"
                    rel="noopener"
                    class=(outline.clone())
                >
                    "OBS Overlay ↗"
                </a>
            </div>
            <div id="events-workspace" class="empty:hidden">
                workspace(
                    selection: $(panel.get()),
                    panel: panel.clone(),
                    variables_revision: variables_revision.clone(),
                    revision: $(variables_revision.get())
                )
            </div>
            automation_list(panel: panel.clone())
        </section>
    })
}

#[shard]
async fn workspace(
    cx: &Cx,
    selection: String,
    panel: Signal<String>,
    variables_revision: Signal<bool>,
    #[allow(unused_variables)] revision: bool,
) -> Result<impl View> {
    Ok(live! {
        match selection.as_str() {
            "" => emit! {},
            "variables" => emit! {
                variables_panel(
                    panel: panel.clone(),
                    revision: variables_revision.clone()
                )
            },
            "memory" => emit! { memory_panel(panel: panel.clone()) },
            _ => {
                let app: &AppHandle = context(cx);
                let id = selection.parse::<u64>().ok();
                let definition = if let Some(id) = id {
                    let snapshot = app
                        .chat
                        .automations()
                        .await
                        .map_err(topcoat::Error::from_anyhow)?;
                    let Some(automation) = snapshot
                        .automations
                        .into_iter()
                        .find(|automation| automation.id == id) else {
                        return emit! { <p role="status">"This handler no longer exists."</p> };
                    };
                    automation.definition
                } else {
                    AutomationDefinition {
                        name: String::new(),
                        trigger: AutomationTrigger::Chat,
                        pattern: String::new(),
                        script: rtmp_core::chat::automations::runtime::EXAMPLE_SCRIPT.to_owned(

                        ),
                        enabled: false,
                        consume: false,
                    }
                };
                emit! {
                    automation_editor(
                        id: id,
                        definition: definition,
                        panel: panel.clone(),
                        selection: selection.clone()
                    )
                }
            }
        }
    })
}

#[shard]
async fn automation_list(cx: &Cx, panel: Signal<String>) -> Result<impl View> {
    Ok(live! {
        let app: &AppHandle = context(cx);
        let mut changes = app.chat.subscribe_changes();
        let mut stream = app.stream.subscribe_status();
        loop {
            changes.borrow_and_update();
            stream.borrow_and_update();
            let token = emit! { automations_panel(panel: panel.clone()) }?;
            if !connected(cx) {
                break Ok(token);
            }
            tokio::select! {
                result = changes.changed() => if result.is_err() { break Ok(token); },
                result = stream.changed() => if result.is_err() { break Ok(token); },
            }
        }
    })
}

#[component]
async fn automations_panel(cx: &Cx, panel: Signal<String>) -> Result<impl View> {
    let app: &AppHandle = context(cx);
    let snapshot = app
        .chat
        .automations()
        .await
        .map_err(topcoat::Error::from_anyhow)?;
    let is_live = app.stream.status().state == StreamState::Live;
    Ok(view! {
        <div class="hud-panel overflow-x-auto !gap-0" data-automation-list="">
            <table class="w-full text-left text-xs">
                <thead class="hud-label border-b border-border">
                    <tr>
                        <th class="w-px whitespace-nowrap py-3 pr-8 pl-4 font-medium">
                            "Name"
                        </th>
                        <th class="w-px whitespace-nowrap py-3 pr-8 pl-4 font-medium">
                            "Event type"
                        </th>
                        <th class="w-full px-4 py-3 font-medium">"Pattern"</th>
                        <th
                            class="w-px whitespace-nowrap px-4 py-3 text-right font-medium"
                        >
                            "Actions"
                        </th>
                    </tr>
                </thead>
                <tbody class="divide-y divide-border">
                    if snapshot.automations.is_empty() {
                        <tr>
                            <td
                                colspan="4"
                                class="hud-description px-4 py-6 text-center"
                            >
                                "No handlers configured."
                            </td>
                        </tr>
                    } else {
                        #[key(automation.id)]
                        for automation in snapshot.automations {
                            automation_row(
                                automation: automation,
                                is_live: is_live,
                                panel: panel.clone()
                            )
                        }
                    }
                </tbody>
            </table>
        </div>
    })
}

#[shard]
pub async fn automation_log(cx: &Cx) -> Result<impl View> {
    Ok(live! {
        let app: &AppHandle = context(cx);
        let mut changes = app.chat.subscribe_changes();
        loop {
            changes.borrow_and_update();
            let token = emit! { automation_log_entries() }?;
            if !connected(cx) || changes.changed().await.is_err() {
                break Ok(token);
            }
        }
    })
}

#[component]
async fn automation_log_entries(cx: &Cx) -> Result<impl View> {
    let app: &AppHandle = context(cx);
    let snapshot = app
        .chat
        .automations()
        .await
        .map_err(topcoat::Error::from_anyhow)?;
    Ok(view! {
        <div
            data-automation-log=""
            role="log"
            aria-live="polite"
            class="min-h-0 flex-1 overflow-auto bg-black/80 p-4"
        >
            if snapshot.recent.is_empty() {
                <p class="hud-description">"No executions yet"</p>
            } else {
                <div class="flex flex-col gap-2">
                    for run in snapshot.recent {
                        <div
                            class="rounded-md border border-border bg-panel/60 p-3 text-sm"
                        >
                            <p class="font-medium">
                                (format!(
                                    "{} · {} · {}",
                                    run.automation_name,
                                    run.author,
                                    run.source,
                                ))
                            </p>
                            if !run.error.is_empty() {
                                <p class="break-words text-destructive">(run.error)</p>
                            } else {
                                <p class="break-words whitespace-pre-wrap">
                                    (if run.output.is_empty() {
                                        "Completed".to_owned()
                                    } else {
                                        run.output
                                    })
                                </p>
                            }
                        </div>
                    }
                </div>
            }
        </div>
    })
}
