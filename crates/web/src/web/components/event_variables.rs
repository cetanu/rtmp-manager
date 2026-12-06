use crate::web::components::ui::{
    button::{ButtonSize, ButtonVariant, button_variants},
    confirm_delete::confirm_delete,
};
use rtmp_core::config::MAX_EVENT_VARIABLES;
use rtmp_core::server::state::AppHandle;
use topcoat::{
    Result,
    context::{Cx, context},
    runtime::{Event, connected, procedure, record, shard, signal},
    view::{View, attributes, component, element_id, emit, live, view},
};

#[record]
struct VariableInput {
    original_name: Option<String>,
    name: String,
    value: String,
    secret: bool,
}

#[procedure]
async fn save_event_variable(cx: &Cx, input: VariableInput) -> Result<String> {
    let app: &AppHandle = context(cx);
    Ok(app
        .config
        .save_event_variable(input.original_name, input.name, input.value, input.secret)
        .await
        .err()
        .map(|error| error.to_string())
        .unwrap_or_default())
}

#[procedure]
async fn delete_event_variable(cx: &Cx, name: String) -> Result<String> {
    let app: &AppHandle = context(cx);
    Ok(app
        .config
        .delete_event_variable(&name)
        .await
        .err()
        .map(|error| error.to_string())
        .unwrap_or_default())
}

#[component]
pub async fn variables_button(cx: &Cx) -> Result<impl View> {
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
                data-variables-button=""
            >
                "Variables"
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
                            "Variables"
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
                        "Reference plain variables in Rhai as "
                        <code class="font-mono text-foreground">"vars.name"</code>
                        " and secrets as "
                        <code class="font-mono text-foreground">"secret.name"</code>
                        ". Secret values are write-only and redacted from config exports."
                    </p>
                    variables_modal_content()
                </div>
            </dialog>
        </div>
    })
}

#[shard]
async fn variables_modal_content(cx: &Cx) -> Result<impl View> {
    Ok(live! {
        let app: &AppHandle = context(cx);
        let mut config_rx = app.config.subscribe();
        loop {
            let current = config_rx.borrow_and_update().clone();
            let rows: Vec<(String, String, bool)> = current
                .event_variables
                .iter()
                .map(
                    |(name, var)| {
                        // Never send secret values to the browser DOM.
                        let visible_value = if var.secret {
                            String::new()
                        } else {
                            var.value.clone()
                        };
                        (name.clone(), visible_value, var.secret)
                    },
                )
                .collect();
            let token = emit! { variables_list(rows: rows) }?;
            if !connected(cx) {
                break Ok(token);
            }
            if config_rx
                .wait_for(|next| next.event_variables != current.event_variables)
                .await
                .is_err() {
                break Ok(token);
            }
        }
    })
}

#[component]
async fn variable_row(
    cx: &Cx,
    original_name: String,
    initial_value: String,
    was_secret: bool,
) -> Result<impl View> {
    let key = signal(cx, || original_name.clone());
    let value = signal(cx, || initial_value.clone());
    let secret = signal(cx, || was_secret);
    let pending = signal(cx, || false);
    let error = signal(cx, String::new);
    let outline = button_variants(ButtonVariant::Outline, ButtonSize::Md);
    let orig_for_save = original_name.clone();
    let orig_for_delete = original_name.clone();
    let placeholder = if was_secret {
        "••••••••••••••••••••••••"
    } else {
        "Value"
    };
    Ok(view! {
        <div
            class="flex flex-col gap-2 rounded-md border border-border p-3"
            data-variable-row=(original_name.clone())
        >
            <div
                class="grid grid-cols-1 items-center gap-2 md:grid-cols-[minmax(0,1fr)_minmax(0,1.5fr)_auto_auto]"
            >
                <input
                    aria-label="Variable key"
                    class="min-w-0 rounded-md border border-border bg-background p-2 font-mono text-sm"
                    maxlength="64"
                    placeholder="variable_name"
                    value=(original_name)
                    :value=$(key.get())
                    @input=$(move |event: Event| key.set(event.target.value))
                />
                <input
                    aria-label="Variable value"
                    autocomplete="new-password"
                    class="min-w-0 rounded-md border border-border bg-background p-2 font-mono text-sm"
                    maxlength="8192"
                    type=(if was_secret { "password" } else { "text" })
                    :type=$(if secret.get() { "password" } else { "text" })
                    placeholder=(placeholder)
                    value=(initial_value)
                    :value=$(value.get())
                    @input=$(move |event: Event| value.set(event.target.value))
                />
                <label
                    class=(if was_secret {
                        "hud-label flex items-center gap-2 px-1 opacity-60 cursor-not-allowed"
                    } else {
                        "hud-label flex items-center gap-2 px-1"
                    })
                >
                    <input
                        type="checkbox"
                        aria-label="Mark variable as secret"
                        checked=(was_secret)
                        disabled=(was_secret)
                        :checked=$(secret.get())
                        @change=$(move |event: Event| {
                            if !was_secret {
                                secret.set(event.target.checked);
                            }
                        })
                    />
                    "Secret"
                </label>
                <div class="flex items-center gap-2">
                    <button
                        type="button"
                        class=(outline)
                        :disabled=$(if pending.get() {
                            true
                        } else {
                            key.get().trim().is_empty()
                        })
                        @click=$(async move |_event| {
                            pending.set(true);
                            let next_error = save_event_variable(
                                VariableInput {
                                    original_name: Some(orig_for_save.clone()),
                                    name: key.get(),
                                    value: value.get(),
                                    secret: secret.get(),
                                },
                            ).await;
                            error.set(next_error.clone());
                            if next_error.is_empty() {
                                if secret.get() {
                                    value.set("".to_owned());
                                }
                            }
                            pending.set(false);
                        })
                    >
                        "Save"
                    </button>
                    <div
                        @click=$(async move |_event: Event| {
                            pending.set(true);
                            let message = delete_event_variable(orig_for_delete.clone()).await;
                            if !message.is_empty() {
                                error.set(message);
                                pending.set(false);
                            }
                        })
                    >
                        confirm_delete(
                            attrs: attributes! { type="button" :disabled=$(pending.get()) }
                        )
                    </div>
                </div>
            </div>
            <p
                role="alert"
                class="text-xs text-destructive"
                :hidden=$(error.get().is_empty())
            >
                $(error.get())
            </p>
        </div>
    })
}

#[component]
async fn variables_list(cx: &Cx, rows: Vec<(String, String, bool)>) -> Result<impl View> {
    let new_key = signal(cx, String::new);
    let new_value = signal(cx, String::new);
    let new_secret = signal(cx, || false);
    let pending = signal(cx, || false);
    let error = signal(cx, String::new);
    let primary = button_variants(ButtonVariant::Primary, ButtonSize::Md);
    let count = rows.len();
    Ok(view! {
        <div class="flex flex-col gap-3" data-variable-list="">
            if rows.is_empty() {
                <p class="hud-description">"No variables configured."</p>
            } else {
                <div class="flex flex-col gap-2">
                    #[key(format!("{name}:{was_secret}"))]
                    for (name, visible_value, was_secret) in rows {
                        variable_row(
                            original_name: name,
                            initial_value: visible_value,
                            was_secret: was_secret
                        )
                    }
                </div>
            }
            <div class="mt-2 flex flex-col gap-2 border-t border-border pt-4">
                <h3 class="hud-label text-foreground">
                    (format!("Add variable ({count}/{MAX_EVENT_VARIABLES})"))
                </h3>
                <div
                    class="grid grid-cols-1 items-center gap-2 md:grid-cols-[minmax(0,1fr)_minmax(0,1.5fr)_auto_auto]"
                >
                    <input
                        aria-label="New variable key"
                        class="min-w-0 rounded-md border border-border bg-background p-2 font-mono text-sm"
                        maxlength="64"
                        placeholder="discord_webhook"
                        :value=$(new_key.get())
                        @input=$(move |event: Event| new_key.set(event.target.value))
                    />
                    <input
                        aria-label="New variable value"
                        autocomplete="new-password"
                        class="min-w-0 rounded-md border border-border bg-background p-2 font-mono text-sm"
                        maxlength="8192"
                        type="text"
                        :type=$(if new_secret.get() { "password" } else { "text" })
                        placeholder="Value"
                        :value=$(new_value.get())
                        @input=$(move |event: Event| new_value.set(event.target.value))
                    />
                    <label class="hud-label flex items-center gap-2 px-1">
                        <input
                            type="checkbox"
                            aria-label="New variable is secret"
                            :checked=$(new_secret.get())
                            @change=$(move |event: Event| new_secret.set(
                                    event.target.checked,
                                ))
                        />
                        "Secret"
                    </label>
                    <button
                        type="button"
                        class=(primary)
                        :disabled=$(if pending.get() {
                            true
                        } else if new_key.get().trim().is_empty() {
                            true
                        } else {
                            new_value.get().is_empty()
                        })
                        @click=$(async move |_event| {
                            pending.set(true);
                            let next_error = save_event_variable(
                                VariableInput {
                                    original_name: None,
                                    name: new_key.get(),
                                    value: new_value.get(),
                                    secret: new_secret.get(),
                                },
                            ).await;
                            error.set(next_error.clone());
                            if next_error.is_empty() {
                                new_key.set("".to_owned());
                                new_value.set("".to_owned());
                                new_secret.set(false);
                            }
                            pending.set(false);
                        })
                    >
                        "Add"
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
        </div>
    })
}
