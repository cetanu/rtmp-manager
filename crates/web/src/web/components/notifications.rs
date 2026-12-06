use crate::web::components::ui::{
    button::{ButtonSize, ButtonVariant, button_variants},
    confirm_delete::confirm_delete,
    form::{field_description, form_field, secret_input},
    input::input,
    switch::switch,
    textarea::textarea,
};
use rtmp_core::config::NotificationRuleInput;
use rtmp_core::notifications::{
    MAX_NOTIFICATION_RULES, NotificationDelivery, NotificationFormat, NotificationRule,
    NotificationTrigger,
};
use rtmp_core::server::state::AppHandle;
use topcoat::{
    Result,
    context::{Cx, context},
    runtime::{Event, connected, procedure, record, shard, signal},
    view::{View, attributes, component, element_id, emit, live, view},
};

#[record]
struct RuleDraft {
    id: Option<String>,
    name: String,
    enabled: bool,
    trigger: String,
    inactive_days: String,
    repeat_daily: bool,
    format: String,
    message: String,
    webhook_url: String,
    clear_webhook_url: bool,
}

#[procedure]
async fn save_notification(cx: &Cx, draft: RuleDraft) -> Result<String> {
    let (trigger, inactive_days) = match draft.trigger.as_str() {
        "stream_started" => (NotificationTrigger::StreamStarted, None),
        "stream_inactive" => match draft.inactive_days.parse::<u16>() {
            Ok(days) => (NotificationTrigger::StreamInactive, Some(days)),
            Err(_) => return Ok("Enter a whole number of days between 1 and 365".into()),
        },
        _ => return Ok("Select a notification trigger".into()),
    };
    let format = match draft.format.as_str() {
        "discord" => NotificationFormat::Discord,
        "json" => NotificationFormat::Json,
        _ => return Ok("Select a webhook format".into()),
    };
    let app: &AppHandle = context(cx);
    Ok(app
        .config
        .save_notification_rule(NotificationRuleInput {
            id: draft.id,
            name: draft.name,
            enabled: draft.enabled,
            trigger,
            inactive_days,
            repeat_daily: draft.repeat_daily,
            format,
            message: draft.message,
            webhook_url: Some(draft.webhook_url),
            clear_webhook_url: draft.clear_webhook_url,
        })
        .await
        .err()
        .map(|error| error.to_string())
        .unwrap_or_default())
}

#[procedure]
async fn delete_notification(cx: &Cx, id: String) -> Result<String> {
    let app: &AppHandle = context(cx);
    Ok(app
        .config
        .delete_notification_rule(&id)
        .await
        .err()
        .map(|error| error.to_string())
        .unwrap_or_default())
}

#[procedure]
async fn test_notification(cx: &Cx, id: String) -> Result<String> {
    let app: &AppHandle = context(cx);
    let config = app.config.get();
    let Some(rule) = config.notification_rules.iter().find(|rule| rule.id == id) else {
        return Ok("Notification rule no longer exists".into());
    };
    Ok(
        match rule
            .send_test(&app.notification_log, &app.http_client, &config.targets)
            .await
        {
            Ok(()) => "Test webhook delivered".into(),
            Err(error) => format!("{error:#}"),
        },
    )
}

#[component]
pub async fn notifications(cx: &Cx) -> Result<impl View> {
    Ok(view! {
        <div class="grid items-start gap-4 md:grid-cols-2">
            <section
                class="hud-panel min-h-40 min-w-0 !gap-0"
                aria-labelledby="notification-rules-heading"
            >
                <h2
                    id="notification-rules-heading"
                    class="hud-label border-b border-border p-4 text-foreground"
                >
                    "notifications"
                </h2>
                configured_notifications()
            </section>
            <section
                class="hud-panel min-h-40 min-w-0 !gap-0"
                aria-labelledby="notification-log-heading"
            >
                <h2
                    id="notification-log-heading"
                    class="hud-label border-b border-border p-4 text-foreground"
                >
                    "Notifications sent"
                </h2>
                delivery_log()
            </section>
        </div>
    })
}

#[shard]
async fn configured_notifications(cx: &Cx) -> Result<impl View> {
    Ok(live! {
        let app: &AppHandle = context(cx);
        let mut config = app.config.subscribe();
        loop {
            let current = config.borrow_and_update().clone();
            let token = emit! {
                notification_list(rules: current.notification_rules.clone())
            }?;
            if !connected(cx)
                || config
                    .wait_for(
                        |next| next.notification_rules != current.notification_rules,
                    )
                    .await
                    .is_err() {
                break Ok(token);
            }
        }
    })
}

#[component]
async fn notification_list(cx: &Cx, rules: Vec<NotificationRule>) -> Result<impl View> {
    let can_add = rules.len() < MAX_NOTIFICATION_RULES;
    Ok(view! {
        <div class="flex min-w-0 flex-col gap-3 p-4" data-notification-list="">
            if can_add {
                <div class="self-start">notification_editor(rule: None)</div>
            }
            if rules.is_empty() {
                <p class="hud-description">"No notification rules configured."</p>
            }
            #[key(rule.id.clone())]
            for rule in rules {
                notification_row(rule: rule)
            }
        </div>
    })
}

#[shard]
async fn delivery_log(cx: &Cx) -> Result<impl View> {
    Ok(live! {
        let app: &AppHandle = context(cx);
        let mut changed = app.notification_log.subscribe();
        loop {
            let entries = app
                .notification_log
                .recent()
                .await
                .inspect_err(
                    |error| {
                        tracing::warn!(%error, "Failed to load notification deliveries");
                    },
                );
            let token = emit! {
                <div
                    role="log"
                    aria-labelledby="notification-log-heading"
                    class="max-h-[70vh] overflow-y-auto"
                >
                    match entries {
                        Ok(entries) => {
                            delivery_entries(entries: entries)
                        }
                        Err(_) => {
                            <p class="px-4 py-5 text-sm text-destructive">
                                "Could not load the delivery log."
                            </p>
                        }
                    }
                </div>
            }?;
            if !connected(cx) || changed.changed().await.is_err() {
                break Ok(token);
            }
        }
    })
}

#[component]
async fn delivery_entries(cx: &Cx, entries: Vec<NotificationDelivery>) -> Result<impl View> {
    Ok(view! {
        if entries.is_empty() {
            <p class="hud-description px-4 py-5">"No notification deliveries yet."</p>
        } else {
            <ol class="divide-y divide-border">
                #[key(entry.id)]
                for entry in entries {
                    <li class="flex flex-col gap-1 px-4 py-3">
                        <div
                            class="flex flex-wrap items-baseline justify-between gap-x-3 gap-y-1"
                        >
                            <span class="min-w-0 wrap-anywhere text-sm font-semibold">
                                (entry.rule_name)
                            </span>
                            <span class="font-mono text-xs text-muted-foreground">
                                if let Some(datetime) = rtmp_core::util::to_localized_datetime(
                                    entry.finished_at_ms.into(),
                                ) {
                                    (datetime)
                                }
                            </span>
                        </div>
                        <div
                            class="flex flex-wrap items-center gap-x-3 gap-y-1 text-xs"
                        >
                            <span class="text-muted-foreground">(entry.trigger)</span>
                            if entry.test {
                                <span class="text-muted-foreground">"Test"</span>
                            }
                            if entry.error.is_some() {
                                <span class="font-medium text-destructive">"Failed"</span>
                            } else {
                                <span class="font-medium text-signal">"Delivered"</span>
                            }
                        </div>
                        if let Some(error) = entry.error {
                            <p class="wrap-anywhere text-xs text-destructive">
                                (error)
                            </p>
                        }
                    </li>
                }
            </ol>
        }
    })
}

#[component]
async fn notification_row(cx: &Cx, rule: NotificationRule) -> Result<impl View> {
    let id = rule.id.clone();
    let test_id = id.clone();
    let enabled = rule.enabled;
    let status = if enabled { "Enabled" } else { "Disabled" };
    let configured = rule.webhook_url.is_some();
    let pending = signal(cx, || false);
    let testing = signal(cx, || false);
    let result = signal(cx, String::new);
    let error = signal(cx, String::new);
    let outline = button_variants(ButtonVariant::Outline, ButtonSize::Md);
    Ok(view! {
        <article
            class="flex flex-col gap-3 rounded-md border border-border p-4"
            data-notification-id=(&id)
        >
            <div class="flex flex-wrap items-center justify-between gap-3">
                <div class="flex min-w-0 items-center gap-2">
                    <span
                        role="img"
                        aria-label=(status)
                        title=(status)
                        class=(if enabled {
                            "hud-dot bg-signal text-signal"
                        } else {
                            "hud-dot bg-live text-live"
                        })
                    ></span>
                    <h3 class="min-w-0 wrap-anywhere font-semibold">
                        (rule.name.clone())
                    </h3>
                    <span
                        class="rounded border border-border bg-white/5 px-1.5 py-0.5 font-mono text-xs tracking-[0.12em] text-muted-foreground uppercase"
                    >
                        (rule.trigger.label())
                    </span>
                </div>
                <div class="flex flex-wrap gap-2">
                    notification_editor(rule: Some(rule))
                    if configured {
                        <button
                            type="button"
                            class=(outline)
                            :disabled=$(testing.get())
                            @click=$(async move |_event: Event| {
                                testing.set(true);
                                result.set(test_notification(test_id.clone()).await);
                                testing.set(false);
                            })
                        >
                            "Test webhook"
                        </button>
                    }
                    <div
                        @click=$(async move |_event: Event| {
                            pending.set(true);
                            let message = delete_notification(id.clone()).await;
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
                role="status"
                class="text-xs text-muted-foreground"
                :hidden=$(result.get().is_empty())
            >
                $(result.get())
            </p>
            <p
                role="alert"
                class="text-xs text-destructive"
                :hidden=$(error.get().is_empty())
            >
                $(error.get())
            </p>
        </article>
    })
}

#[component]
async fn notification_editor(cx: &Cx, rule: Option<NotificationRule>) -> Result<impl View> {
    let id = rule.as_ref().map(|rule| rule.id.clone());
    let editing = id.is_some();
    let saved_name = rule
        .as_ref()
        .map_or_else(String::new, |rule| rule.name.clone());
    let saved_trigger = if rule
        .as_ref()
        .is_some_and(|rule| rule.trigger == NotificationTrigger::StreamInactive)
    {
        "stream_inactive"
    } else {
        "stream_started"
    };
    let saved_days = rule
        .as_ref()
        .map_or(7, |rule| rule.inactive_days)
        .to_string();
    let saved_format = if rule
        .as_ref()
        .is_some_and(|rule| rule.format == NotificationFormat::Json)
    {
        "json"
    } else {
        "discord"
    };
    let saved_repeat = rule.as_ref().is_some_and(|rule| rule.repeat_daily);
    let saved_enabled = rule.as_ref().is_some_and(|rule| rule.enabled);
    let saved_message = rule
        .as_ref()
        .map_or_else(String::new, |rule| rule.message.clone());
    let configured = rule.is_some_and(|rule| rule.webhook_url.is_some());

    let dialog_id = element_id(cx);
    let title_id = element_id(cx);
    let name_id = element_id(cx);
    let trigger_id = element_id(cx);
    let days_id = element_id(cx);
    let format_id = element_id(cx);
    let url_id = element_id(cx);
    let message_id = element_id(cx);
    let name = signal(cx, || saved_name.clone());
    let trigger = signal(cx, || saved_trigger.to_owned());
    let inactive_days = signal(cx, || saved_days.clone());
    let repeat_daily = signal(cx, || saved_repeat);
    let format = signal(cx, || saved_format.to_owned());
    let message = signal(cx, || saved_message.clone());
    let enabled = signal(cx, || saved_enabled);
    let webhook_url = signal(cx, String::new);
    let clear_webhook_url = signal(cx, || false);
    let pending = signal(cx, || false);
    let error = signal(cx, String::new);
    let outline = button_variants(ButtonVariant::Outline, ButtonSize::Md);
    let primary = button_variants(ButtonVariant::Primary, ButtonSize::Md);
    Ok(view! {
        <div class="flex flex-col gap-3">
            <button
                type="button"
                class=(outline.clone())
                commandfor=(&dialog_id)
                command="show-modal"
                aria-haspopup="dialog"
                :disabled=$(pending.get())
                @click=$(move |_event| {
                    name.set(saved_name.clone());
                    trigger.set(saved_trigger.to_owned());
                    inactive_days.set(saved_days.clone());
                    repeat_daily.set(saved_repeat);
                    format.set(saved_format.to_owned());
                    message.set(saved_message.clone());
                    enabled.set(saved_enabled);
                    webhook_url.set("".to_owned());
                    clear_webhook_url.set(false);
                    error.set("".to_owned());
                })
            >
                (if editing { "Edit" } else { "Add notification" })
            </button>
            <dialog
                id=(&dialog_id)
                aria-labelledby=(&title_id)
                closedby="any"
                class="fixed inset-0 m-auto max-h-[90dvh] w-[calc(100%-2rem)] max-w-3xl overflow-y-auto rounded-lg border border-border bg-background p-6 text-foreground shadow-lg backdrop:bg-black/60"
            >
                <div class="flex flex-col gap-4">
                    <h2 id=(&title_id) class="hud-label font-semibold text-foreground">
                        (if editing { "Edit notification" } else { "Add notification" })
                    </h2>
                    form_field(
                        control_id: name_id.clone(),
                        label_text: "Name",
                        input(
                            attrs: attributes! {
                                id=(name_id)
                                maxlength="100"
                                autofocus=(true)
                                :value=$(name.get())
                                @input=$(move |event: Event| name.set(event.target.value))
                            }
                        )
                    )
                    form_field(
                        control_id: trigger_id.clone(),
                        label_text: "Trigger",
                        <select
                            id=(trigger_id)
                            class="rounded-md border border-border bg-background p-2 text-sm"
                            :value=$(trigger.get())
                            @change=$(move |event: Event| trigger.set(event.target.value))
                        >
                            <option
                                value="stream_started"
                                selected=(saved_trigger == "stream_started")
                            >
                                "Stream started"
                            </option>
                            <option
                                value="stream_inactive"
                                selected=(saved_trigger == "stream_inactive")
                            >
                                "Stream inactive"
                            </option>
                        </select>
                    )
                    <div
                        :hidden=$(trigger.get() != "stream_inactive")
                        class="space-y-3"
                    >
                        form_field(
                            control_id: days_id.clone(),
                            label_text: "Days since publishing ended",
                            input(
                                attrs: attributes! {
                                    type="number"
                                    id=(days_id)
                                    min="1"
                                    max="365"
                                    :value=$(inactive_days.get())
                                    @input=$(move |event: Event| inactive_days.set(
                                            event.target.value,
                                        ))
                                }
                            )
                        )
                        <label class="hud-label flex items-center gap-2">
                            switch(
                                attrs: attributes! {
                                    checked=(saved_repeat)
                                    :checked=$(repeat_daily.get())
                                    @change=$(move |event: Event| repeat_daily.set(
                                            event.target.checked,
                                        ))
                                }
                            )
                            "Repeat every 24 hours"
                        </label>
                    </div>
                    form_field(
                        control_id: format_id.clone(),
                        label_text: "Webhook format",
                        <select
                            id=(format_id)
                            class="rounded-md border border-border bg-background p-2 text-sm"
                            :value=$(format.get())
                            @change=$(move |event: Event| format.set(event.target.value))
                        >
                            <option
                                value="discord"
                                selected=(saved_format == "discord")
                            >
                                "Discord"
                            </option>
                            <option value="json" selected=(saved_format == "json")>
                                "Generic JSON"
                            </option>
                        </select>
                    )
                    form_field(
                        control_id: url_id.clone(),
                        label_text: "Webhook URL",
                        secret_input(
                            control_id: url_id,
                            attrs: attributes! {
                                autocomplete="new-password"
                                placeholder=(if configured {
                                    "••••••••••••••••••••••••"
                                } else {
                                    "https://…"
                                })
                                :value=$(webhook_url.get())
                                :disabled=$(clear_webhook_url.get())
                                @input=$(move |event: Event| webhook_url.set(
                                        event.target.value,
                                    ))
                            }
                        )
                        if configured {
                            <label class="hud-label flex items-center gap-2">
                                switch(
                                    attrs: attributes! {
                                        checked=(false)
                                        :checked=$(clear_webhook_url.get())
                                        @change=$(move |event: Event| clear_webhook_url.set(
                                                event.target.checked,
                                            ))
                                    }
                                )
                                "Clear saved webhook URL"
                            </label>
                        }
                    )
                    form_field(
                        control_id: message_id.clone(),
                        label_text: "Message",
                        textarea(
                            attrs: attributes! {
                                id=(message_id)
                                maxlength="2000"
                                placeholder="Leave blank for the default message"
                                :value=$(message.get())
                                @input=$(move |event: Event| message.set(event.target.value))
                            }
                        )
                        <div :hidden=$(trigger.get() != "stream_inactive")>
                            field_description(
                                "Use {days} to insert the number of days since publishing ended."
                            )
                        </div>
                    )
                    <label class="hud-label flex items-center gap-2">
                        switch(
                            attrs: attributes! {
                                checked=(saved_enabled)
                                :checked=$(enabled.get())
                                :disabled=$(clear_webhook_url.get())
                                @change=$(move |event: Event| enabled.set(
                                        event.target.checked,
                                    ))
                            }
                        )
                        "Enabled"
                    </label>
                    <div class="flex gap-2">
                        <button
                            type="button"
                            class=(primary)
                            :disabled=$(pending.get())
                            @click=$(async move |_event: Event| {
                                pending.set(true);
                                // Close the native modal before the live list updates its markup.
                                raw!(
                                    "document.getElementById(${dialog_id}.toString())?.close();",
                                    (),
                                );
                                error.set(
                                    save_notification(
                                        RuleDraft {
                                            id: id.clone(),
                                            name: name.get(),
                                            enabled: enabled.get(),
                                            trigger: trigger.get(),
                                            inactive_days: inactive_days.get(),
                                            repeat_daily: repeat_daily.get(),
                                            format: format.get(),
                                            message: message.get(),
                                            webhook_url: webhook_url.get(),
                                            clear_webhook_url: clear_webhook_url.get(),
                                        },
                                    ).await,
                                );
                                if error.get().is_empty() {
                                    webhook_url.set("".to_owned());
                                } else {
                                    raw!(
                                        "document.getElementById(${dialog_id}.toString())?.showModal();",
                                        (),
                                    );
                                }
                                pending.set(false);
                            })
                        >
                            "Save"
                        </button>
                        <button
                            type="button"
                            class=(outline)
                            commandfor=(&dialog_id)
                            command="close"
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
            </dialog>
        </div>
    })
}
