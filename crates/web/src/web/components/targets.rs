use crate::web::components::platform_style::{
    platform_button_class, platform_icon, platform_style,
};
use crate::web::components::ui::button::{ButtonSize, ButtonVariant, button_variants};
use crate::web::components::ui::card::{card, card_content, card_footer};
use crate::web::components::ui::confirm_delete::confirm_delete;
use crate::web::components::ui::form::{
    clearable_secret_field, form_field, secret_input, switch_field,
};
use crate::web::components::ui::input::input;
use crate::web::components::ui::toggle_button::toggle_button;
use rtmp_core::config::{TargetConfig, TargetGroupConfig, TargetPlatform, TargetPlatformKind};
use rtmp_core::oauth::OAuthConnectionStatus;
use rtmp_core::server::state::AppHandle;
use serde::Deserialize;
use topcoat::{
    Result,
    context::{Cx, context},
    router::parse_query_params,
    runtime::{Event, connected, procedure, shard, signal},
    view::{View, ViewExt, attributes, component, element_id, emit, live, view},
};

#[derive(Debug, Default, Deserialize)]
struct TargetsPageQuery {
    #[serde(default)]
    oauth_connected: Option<String>,
    #[serde(default)]
    oauth_error: Option<String>,
}

#[procedure]
async fn set_target_enabled(cx: &Cx, index: usize, name: String, enabled: bool) -> Result<String> {
    let app: &AppHandle = context(cx);
    match app
        .config
        .set_target_enabled(index, Some(&name), enabled)
        .await
    {
        Ok(_) => Ok(String::new()),
        Err(error) => {
            tracing::error!("Failed to update target enabled state: {error:#}");
            Ok(error.to_string())
        }
    }
}

#[procedure]
async fn disconnect_target_oauth(cx: &Cx, target_id: String) -> Result<String> {
    let app: &AppHandle = context(cx);
    match app.disconnect_target_oauth(&target_id).await {
        Ok(()) => Ok(String::new()),
        Err(error) => {
            tracing::error!("Failed to disconnect OAuth for target {target_id}: {error:#}");
            Ok(error.to_string())
        }
    }
}

#[procedure]
async fn set_target_chat_ingest(cx: &Cx, target_id: String, enabled: bool) -> Result<String> {
    let app: &AppHandle = context(cx);
    match app.set_target_chat_ingest(&target_id, enabled).await {
        Ok(()) => Ok(String::new()),
        Err(error) => {
            tracing::error!("Failed to update chat ingest for target {target_id}: {error:#}");
            Ok(format!("{error:#}"))
        }
    }
}

#[procedure]
async fn add_target_proc(cx: &Cx, kind: String) -> Result<String> {
    let app: &AppHandle = context(cx);
    let Some(kind) = TargetPlatformKind::parse(&kind) else {
        return Ok(format!("Unknown target platform '{kind}'"));
    };
    match app.config.add_target(kind).await {
        Ok(_) => Ok(String::new()),
        Err(error) => {
            tracing::error!("Failed to add target: {error:#}");
            Ok(error.to_string())
        }
    }
}

#[procedure]
async fn remove_target_proc(cx: &Cx, target_id: String) -> Result<String> {
    let app: &AppHandle = context(cx);
    match app.config.remove_target(&target_id).await {
        Ok((_, _, chat_changed)) => {
            if let Err(error) = app.disconnect_target_oauth(&target_id).await {
                tracing::warn!(target_id = %target_id, "Failed to clean up OAuth token for removed target: {error:#}");
            }
            if chat_changed && let Err(error) = app.apply_chat_config().await {
                tracing::error!(
                    "Failed to apply chat configuration after target removal: {error:#}"
                );
            }
            Ok(String::new())
        }
        Err(error) => {
            tracing::error!("Failed to remove target {target_id}: {error:#}");
            Ok(error.to_string())
        }
    }
}

#[procedure]
async fn add_target_group_proc(cx: &Cx) -> Result<String> {
    let app: &AppHandle = context(cx);
    match app.config.add_target_group(None).await {
        Ok(_) => Ok(String::new()),
        Err(error) => {
            tracing::error!("Failed to add target group: {error:#}");
            Ok(error.to_string())
        }
    }
}

#[procedure]
async fn rename_target_group_proc(cx: &Cx, group_id: String, name: String) -> Result<String> {
    let app: &AppHandle = context(cx);
    match app.config.rename_target_group(&group_id, &name).await {
        Ok(_) => Ok(String::new()),
        Err(error) => {
            tracing::error!("Failed to rename target group {group_id}: {error:#}");
            Ok(error.to_string())
        }
    }
}

#[procedure]
async fn set_target_group_enabled_proc(cx: &Cx, group_id: String, enabled: bool) -> Result<String> {
    let app: &AppHandle = context(cx);
    match app
        .config
        .set_target_group_enabled(&group_id, enabled)
        .await
    {
        Ok(_) => Ok(String::new()),
        Err(error) => {
            tracing::error!("Failed to update target group {group_id} enabled state: {error:#}");
            Ok(error.to_string())
        }
    }
}

#[procedure]
async fn remove_target_group_proc(cx: &Cx, group_id: String) -> Result<String> {
    let app: &AppHandle = context(cx);
    match app.config.remove_target_group(&group_id).await {
        Ok(_) => Ok(String::new()),
        Err(error) => {
            tracing::error!("Failed to remove target group {group_id}: {error:#}");
            Ok(error.to_string())
        }
    }
}

#[procedure]
async fn set_target_group_proc(cx: &Cx, target_id: String, group_id: String) -> Result<String> {
    let app: &AppHandle = context(cx);
    let group_id = if group_id.trim().is_empty() {
        None
    } else {
        Some(group_id.as_str())
    };
    match app.config.set_target_group(&target_id, group_id).await {
        Ok(_) => Ok(String::new()),
        Err(error) => {
            tracing::error!("Failed to assign target {target_id} to group: {error:#}");
            Ok(error.to_string())
        }
    }
}

#[shard]
async fn targets_list(cx: &Cx) -> Result<impl View> {
    Ok(live! {
        let app: &AppHandle = context(cx);
        let mut changed = app.config.subscribe();
        loop {
            let token = emit! { targets_grid() }?;
            if !connected(cx) || changed.changed().await.is_err() {
                break Ok(token);
            }
        }
    })
}

#[component]
async fn targets_grid(cx: &Cx) -> Result<impl View> {
    let app: &AppHandle = context(cx);
    let config = app.config.get();
    let targets = config.targets.clone();
    let groups = config.target_groups.clone();
    let oauth_statuses = app.oauth.list_statuses().await.unwrap_or_default();

    let ungrouped_targets: Vec<(usize, TargetConfig)> = targets
        .iter()
        .enumerate()
        .filter(|(_, target)| {
            target
                .group_id
                .as_deref()
                .is_none_or(|gid| !groups.iter().any(|group| group.id == gid))
        })
        .map(|(index, target)| (index, target.clone()))
        .collect();

    Ok(view! {
        if groups.is_empty() {
            if !targets.is_empty() {
                <div id="targetsContainer" class="grid gap-3">
                    #[key(target.id.clone())]
                    for (index, target) in targets.into_iter().enumerate() {
                        let status = oauth_statuses.get(&target.id).cloned();
                        target_item(
                            index: index,
                            target: target,
                            oauth_status: status,
                            groups: Vec::new()
                        )
                    }
                </div>
            } else {
                <p class="hud-description">"No targets configured."</p>
            }
        } else {
            <div id="targetsContainer" class="grid gap-4">
                #[key(group.id.clone())]
                for (group_index, group) in groups.iter().cloned().enumerate() {
                    let group_targets: Vec<(usize, TargetConfig)> = targets
                        .iter()
                        .enumerate()
                        .filter(
                            |(_, target)| target.group_id.as_deref()
                                    == Some(group.id.as_str()),
                        )
                        .map(|(index, target)| (index, target.clone()))
                        .collect();
                    target_group_section(
                        group_index: group_index,
                        group: group,
                        group_targets: group_targets,
                        all_groups: groups.clone(),
                        oauth_statuses: oauth_statuses.clone()
                    )
                }
                if !ungrouped_targets.is_empty() {
                    <div class="grid gap-2.5">
                        <div class="flex items-center gap-2 pt-1">
                            <span class="hud-label">"Ungrouped"</span>
                        </div>
                        <div class="grid gap-3">
                            #[key(target.id.clone())]
                            for (index, target) in ungrouped_targets {
                                let status = oauth_statuses.get(&target.id).cloned();
                                target_item(
                                    index: index,
                                    target: target,
                                    oauth_status: status,
                                    groups: groups.clone()
                                )
                            }
                        </div>
                    </div>
                }
            </div>
        }
    })
}

#[component]
async fn target_group_section(
    cx: &Cx,
    group_index: usize,
    group: TargetGroupConfig,
    group_targets: Vec<(usize, TargetConfig)>,
    all_groups: Vec<TargetGroupConfig>,
    oauth_statuses: std::collections::HashMap<String, OAuthConnectionStatus>,
) -> Result<impl View> {
    let group_enabled = signal(cx, || group.enabled);
    let group_pending = signal(cx, || false);
    let group_error = signal(cx, String::new);
    let group_name = signal(cx, || group.name.clone());
    let collapsed = signal(cx, || !group.enabled);
    let toggle_group_id = group.id.clone();
    let rename_group_id = group.id.clone();
    let delete_group_id = group.id.clone();

    Ok(view! {
        <div data-target-group-id=(group.id.clone()) class="grid gap-2.5">
            <input
                type="hidden"
                name=(format!("target_groups[{group_index}][id]"))
                value=(group.id.clone())
            />
            <input
                type="checkbox"
                class="sr-only"
                tabindex="-1"
                aria-hidden="true"
                name=(format!("target_groups[{group_index}][enabled]"))
                value="true"
                checked=(group.enabled)
                :checked=$(group_enabled.get())
            />
            <div
                class="flex flex-wrap items-center justify-between gap-2 border-b border-border/60 pb-2"
            >
                <div class="flex min-w-0 items-center gap-1.5">
                    <button
                        type="button"
                        aria-label=(format!("Collapse or expand group {}", group.name))
                        class="inline-flex h-6 w-6 items-center justify-center rounded-sm font-mono text-xs text-muted-foreground transition-colors hover:bg-white/5 hover:text-foreground"
                        @click=$(move |_event: Event| {
                            collapsed.set(!collapsed.get());
                        })
                    >
                        $(if collapsed.get() { "▸" } else { "▾" })
                    </button>
                    <input
                        type="text"
                        aria-label="Target group name"
                        name=(format!("target_groups[{group_index}][name]"))
                        value=(group.name.clone())
                        :value=$(group_name.get())
                        class="h-7 min-w-0 rounded-sm border border-transparent bg-transparent px-1.5 font-mono text-xs font-semibold uppercase tracking-wider text-foreground transition-colors hover:border-border/60 focus:border-signal focus:bg-background/60 focus:outline-none"
                        @change=$(async move |event: Event| {
                            let prev_name = group_name.get();
                            let next_name = event.target.value;
                            group_name.set(next_name.clone());
                            group_pending.set(true);
                            let err = rename_target_group_proc(
                                rename_group_id.clone(),
                                next_name,
                            ).await;
                            if !err.is_empty() {
                                group_name.set(prev_name);
                            }
                            group_error.set(err);
                            group_pending.set(false);
                        })
                    />
                </div>
                <div class="flex flex-wrap items-center gap-2">
                    toggle_button(
                        attrs: attributes! {
                            aria-label=(format!(
                                "Toggle Enabled for group {}",
                                group.name,
                            ))
                            :aria-checked=$(if group_enabled.get() {
                                "true"
                            } else {
                                "false"
                            })
                            :data-checked=$(group_enabled.get())
                            :disabled=$(group_pending.get())
                            @click=$(async move |_event: Event| {
                                let next_enabled = !group_enabled.get();
                                group_enabled.set(next_enabled);
                                collapsed.set(!next_enabled);
                                group_pending.set(true);
                                let err = set_target_group_enabled_proc(
                                    toggle_group_id.clone(),
                                    next_enabled,
                                ).await;
                                if !err.is_empty() {
                                    group_enabled.set(!next_enabled);
                                    collapsed.set(next_enabled);
                                }
                                group_error.set(err);
                                group_pending.set(false);
                            })
                        },
                        "Enabled"
                    )
                    <div
                        @click=$(async move |_event: Event| {
                            group_pending.set(true);
                            let err = remove_target_group_proc(delete_group_id.clone()).await;
                            if !err.is_empty() {
                                group_error.set(err);
                                group_pending.set(false);
                            }
                        })
                    >
                        confirm_delete(
                            label: format!("Delete group {}", group.name),
                            attrs: attributes! { type="button" :disabled=$(group_pending.get()) }
                        )
                    </div>
                </div>
            </div>
            <p
                role="alert"
                :hidden=$(group_error.get().is_empty())
                class="font-mono text-xs text-live"
            >
                $(group_error.get())
            </p>
            <div
                :hidden=$(collapsed.get())
                class=(if group.enabled {
                    "grid gap-3 border-l-2 border-border/60 pl-3"
                } else {
                    "grid gap-3 border-l-2 border-border/40 pl-3 opacity-55"
                })
            >
                if group_targets.is_empty() {
                    <p class="py-1 font-mono text-xs text-muted-foreground">
                        "Empty group — assign targets from their header menu."
                    </p>
                } else {
                    #[key(target.id.clone())]
                    for (index, target) in group_targets {
                        let status = oauth_statuses.get(&target.id).cloned();
                        target_item(
                            index: index,
                            target: target,
                            oauth_status: status,
                            groups: all_groups.clone()
                        )
                    }
                }
            </div>
        </div>
    })
}

#[component]
pub async fn targets(cx: &Cx) -> Result<impl View> {
    let app: &AppHandle = context(cx);
    let config = app.config.get();
    let redirect_uri = crate::web::oauth_redirect_uri_for_request(cx, &config.server);
    let query = parse_query_params::<TargetsPageQuery>(cx).unwrap_or_default();
    let add_pending = signal(cx, || false);
    let add_error = signal(cx, String::new);

    Ok(view! {
        card(
            card_content(
                attrs: attributes! { class="pt-4 grid gap-3" },
                if let Some(err) = query
                    .oauth_error
                    .as_deref()
                    .filter(|e| !e.trim().is_empty()) {
                    <div
                        class="rounded-sm border border-live/50 bg-live/10 px-3 py-2 font-mono text-xs text-live"
                    >
                        "OAuth error: "
                        (err)
                    </div>
                }
                if query
                    .oauth_connected
                    .as_deref()
                    .is_some_and(|id| !id.trim().is_empty()) {
                    <div
                        class="rounded-sm border border-signal/50 bg-signal/10 px-3 py-2 font-mono text-xs text-signal"
                    >
                        "OAuth account connected successfully."
                    </div>
                }
                <p
                    role="alert"
                    :hidden=$(add_error.get().is_empty())
                    class="font-mono text-xs text-live"
                >
                    $(add_error.get())
                </p>
                targets_list()
            )
            card_footer(
                attrs: attributes! {
                    class="flex flex-wrap items-center justify-between gap-3"
                },
                <div class="flex flex-wrap gap-2">
                    for kind in [
                        TargetPlatformKind::Twitch,
                        TargetPlatformKind::YouTube,
                        TargetPlatformKind::Kick,
                        TargetPlatformKind::X,
                        TargetPlatformKind::Generic,
                    ] {
                        let kind_str = kind.as_str().to_string();
                        let style = platform_style(kind);
                        <button
                            type="button"
                            class=(platform_button_class(kind))
                            :disabled=$(add_pending.get())
                            @click=$(async move |_event: Event| {
                                add_pending.set(true);
                                let err = add_target_proc(kind_str.clone()).await;
                                add_error.set(err);
                                add_pending.set(false);
                            })
                        >
                            <span class=(style.icon_color)>
                                platform_icon(kind: kind, size: 14)
                            </span>
                            <span>(format!("+ {}", kind.display_name()))</span>
                        </button>
                    }
                    <button
                        type="button"
                        class=(button_variants(ButtonVariant::Outline, ButtonSize::Md))
                        :disabled=$(add_pending.get())
                        @click=$(async move |_event: Event| {
                            add_pending.set(true);
                            let err = add_target_group_proc().await;
                            add_error.set(err);
                            add_pending.set(false);
                        })
                    >
                        "+ Group"
                    </button>
                </div>
                <span class="font-mono text-[11px] text-muted-foreground/75 break-all">
                    "OAuth callback: "
                    <code class="select-all text-muted-foreground">(redirect_uri)</code>
                </span>
            )
        )
    })
}

#[component]
pub async fn target_item(
    cx: &Cx,
    index: usize,
    target: TargetConfig,
    oauth_status: Option<OAuthConnectionStatus>,
    groups: Vec<TargetGroupConfig>,
) -> Result<impl View> {
    let name_id = element_id(cx);
    let public_url_id = element_id(cx);
    let url_id = element_id(cx);
    let key_id = element_id(cx);
    let collapsed = signal(cx, || true);
    let enabled = signal(cx, || target.enabled);
    let pending = signal(cx, || false);
    let target_name = target.name.clone();
    let target_id = target.id.clone();
    let chat_target_id = target.id.clone();
    let group_target_id = target.id.clone();
    let delete_target_id = target.id.clone();
    let selected_group_id = signal(cx, || target.group_id.clone().unwrap_or_default());
    let kind = target.platform.kind();
    let has_oauth_creds = target.platform.oauth_credentials().is_some();
    let initially_connected = oauth_status.as_ref().is_some_and(|s| s.connected);
    let connected = signal(cx, || initially_connected);
    let oauth_pending = signal(cx, || false);
    let oauth_error = signal(cx, String::new);
    let chat_ingest_meta = match &target.platform {
        TargetPlatform::YouTube {
            polling_enabled, ..
        } => Some(("YouTube Polling", "polling_enabled", *polling_enabled)),
        TargetPlatform::Kick {
            webhook_enabled, ..
        } => Some(("Kick Chat", "webhook_enabled", *webhook_enabled)),
        TargetPlatform::X {
            webhook_enabled, ..
        } => Some(("X Chat", "webhook_enabled", *webhook_enabled)),
        TargetPlatform::Generic | TargetPlatform::Twitch { .. } => None,
    };
    let chat_ingest_enabled = signal(cx, || {
        chat_ingest_meta
            .map(|(_, _, initial)| initial)
            .unwrap_or(false)
    });
    let chat_ingest_pending = signal(cx, || false);
    let chat_ingest_error = signal(cx, String::new);
    let account_label = oauth_status
        .as_ref()
        .filter(|s| s.connected)
        .map(|s| {
            if s.account_name.is_empty() {
                s.account_id.clone()
            } else {
                s.account_name.clone()
            }
        })
        .unwrap_or_default();
    let style = platform_style(kind);
    let display_name = if target.name.trim().is_empty() {
        kind.default_target_name().to_string()
    } else {
        target.name.clone()
    };

    Ok(view! {
        <div
            data-platform=(kind.as_str())
            class="min-w-0 rounded-sm border border-border bg-background/40 p-3 transition-colors hover:border-white/15 hover:bg-white/[0.02] focus-within:border-white/20 focus-within:bg-white/[0.03]"
        >
            <input
                type="hidden"
                name=(format!("targets[{index}][original_index]"))
                value=(index.to_string())
            />
            <input
                type="hidden"
                name=(format!("targets[{index}][platform][type]"))
                value=(kind.as_str())
            />
            <div class="flex flex-wrap items-center justify-between gap-2">
                <div class="flex min-w-0 flex-wrap items-center gap-2">
                    <button
                        type="button"
                        aria-label=(format!("Collapse or expand target {}", display_name))
                        :aria-expanded=$(if collapsed.get() { "false" } else { "true" })
                        class="inline-flex h-6 w-6 items-center justify-center rounded-sm font-mono text-xs text-muted-foreground transition-colors hover:bg-white/5 hover:text-foreground"
                        @click=$(move |_event: Event| {
                            collapsed.set(!collapsed.get());
                        })
                    >
                        $(if collapsed.get() { "▸" } else { "▾" })
                    </button>
                    <span
                        class=(format!(
                            "inline-flex items-center gap-1.5 rounded-sm border px-2 py-0.5 font-mono text-[11px] font-semibold tracking-wider uppercase {}",
                            style.badge_class,
                        ))
                    >
                        <span class=(style.icon_color)>
                            platform_icon(kind: kind, size: 14)
                        </span>
                        <span>(kind.display_name())</span>
                    </span>
                    <span
                        class="truncate font-mono text-xs font-semibold text-foreground"
                    >
                        (display_name)
                    </span>
                    if !groups.is_empty() {
                        <select
                            aria-label=(format!("Group for {}", target.name))
                            name=(format!("targets[{index}][group_id]"))
                            class="h-6 rounded-sm border border-transparent bg-transparent px-1.5 font-mono text-[11px] text-muted-foreground transition-colors hover:border-border/60 hover:text-foreground focus:border-signal focus:bg-background/60 focus:text-foreground focus:outline-none"
                            :value=$(selected_group_id.get())
                            :disabled=$(pending.get())
                            @change=$(async move |event: Event| {
                                let next_group = event.target.value;
                                let prev_group = selected_group_id.get();
                                selected_group_id.set(next_group.clone());
                                pending.set(true);
                                let err = set_target_group_proc(
                                    group_target_id.clone(),
                                    next_group,
                                ).await;
                                if !err.is_empty() {
                                    selected_group_id.set(prev_group);
                                    chat_ingest_error.set(err);
                                }
                                pending.set(false);
                            })
                        >
                            <option value="" selected=(target.group_id.is_none())>
                                "Ungrouped"
                            </option>
                            for group in groups {
                                <option
                                    value=(group.id.clone())
                                    selected=(target.group_id.as_deref()
                                        == Some(group.id.as_str()))
                                >
                                    (group.name)
                                </option>
                            }
                        </select>
                    }
                </div>
                <div class="flex flex-wrap items-center gap-2">
                    <input
                        type="checkbox"
                        class="sr-only"
                        tabindex="-1"
                        aria-hidden="true"
                        name=(format!("targets[{index}][enabled]"))
                        value="true"
                        checked=(target.enabled)
                        :checked=$(enabled.get())
                    />
                    toggle_button(
                        attrs: attributes! {
                            aria-label=(format!("Toggle Enabled for {}", target.name))
                            :aria-checked=$(if enabled.get() { "true" } else { "false" })
                            :data-checked=$(enabled.get())
                            :disabled=$(pending.get())
                            @click=$(async move |_event: Event| {
                                let next_enabled = !enabled.get();
                                enabled.set(next_enabled);
                                pending.set(true);
                                let next_error = set_target_enabled(
                                    index,
                                    target_name.clone(),
                                    next_enabled,
                                ).await;
                                if !next_error.is_empty() {
                                    enabled.set(!next_enabled);
                                }
                                pending.set(false);
                            })
                        },
                        "Enabled"
                    )
                    if let Some((chat_label, chat_field, initial_chat_enabled)) = chat_ingest_meta {
                        <input
                            type="hidden"
                            name=(format!("targets[{index}][platform][{chat_field}]"))
                            value=(if initial_chat_enabled { "true" } else { "false" })
                            :value=$(if chat_ingest_enabled.get() {
                                "true"
                            } else {
                                "false"
                            })
                        />
                        toggle_button(
                            attrs: attributes! {
                                aria-label=(format!(
                                    "Toggle {chat_label} for {}",
                                    target.name,
                                ))
                                :aria-checked=$(if chat_ingest_enabled.get() {
                                    "true"
                                } else {
                                    "false"
                                })
                                :data-checked=$(chat_ingest_enabled.get())
                                :disabled=$(chat_ingest_pending.get())
                                @click=$(async move |_event: Event| {
                                    let next_enabled = !chat_ingest_enabled.get();
                                    chat_ingest_enabled.set(next_enabled);
                                    chat_ingest_pending.set(true);
                                    let err = set_target_chat_ingest(
                                        chat_target_id.clone(),
                                        next_enabled,
                                    ).await;
                                    if !err.is_empty() {
                                        chat_ingest_enabled.set(!next_enabled);
                                    }
                                    chat_ingest_error.set(err);
                                    chat_ingest_pending.set(false);
                                })
                            },
                            (chat_label)
                        )
                    }
                    if kind != TargetPlatformKind::Generic {
                        <button
                            type="button"
                            :hidden=$(!connected.get())
                            :disabled=$(oauth_pending.get())
                            title=(if account_label.is_empty() {
                                "Connected via OAuth (click to disconnect)".to_string()
                            } else {
                                format!("Connected: {account_label} (click to disconnect)")
                            })
                            class="group inline-flex h-8 cursor-pointer items-center justify-center rounded-sm border border-signal/50 bg-signal/10 px-3 font-mono text-xs font-semibold tracking-[0.12em] text-signal uppercase shadow-xs transition-colors outline-none hover:border-live/50 hover:bg-live/10 hover:text-live focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 focus-visible:ring-offset-background disabled:pointer-events-none disabled:opacity-50"
                            @click=$(async move |_event: Event| {
                                oauth_pending.set(true);
                                let err = disconnect_target_oauth(target_id.clone()).await;
                                if err.is_empty() {
                                    connected.set(false);
                                }
                                oauth_error.set(err);
                                oauth_pending.set(false);
                            })
                        >
                            <span class="group-hover:hidden">"CONNECTED"</span>
                            <span class="hidden group-hover:inline">"DISCONNECT"</span>
                        </button>
                        if has_oauth_creds {
                            <a
                                :hidden=$(connected.get())
                                href=(format!("/api/targets/{}/oauth/start", target.id))
                                class="inline-flex h-8 cursor-pointer items-center justify-center rounded-sm border border-border bg-white/5 px-3 font-mono text-xs font-semibold tracking-[0.12em] text-muted-foreground uppercase shadow-xs transition-colors outline-none hover:border-white/20 hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 focus-visible:ring-offset-background"
                            >
                                "CONNECT OAUTH"
                            </a>
                        }
                    }
                    <div
                        @click=$(async move |_event: Event| {
                            pending.set(true);
                            let err = remove_target_proc(delete_target_id.clone()).await;
                            if !err.is_empty() {
                                chat_ingest_error.set(err);
                                pending.set(false);
                            }
                        })
                    >
                        confirm_delete(
                            label: format!("Delete {}", target.name),
                            attrs: attributes! { type="button" :disabled=$(pending.get()) }
                        )
                    </div>
                </div>
            </div>
            <p
                role="alert"
                :hidden=$(oauth_error.get().is_empty())
                class="mt-2 font-mono text-xs text-live"
            >
                $(oauth_error.get())
            </p>
            <p
                role="alert"
                :hidden=$(chat_ingest_error.get().is_empty())
                class="mt-2 font-mono text-xs text-live"
            >
                $(chat_ingest_error.get())
            </p>
            <div
                data-target-details="true"
                :hidden=$(collapsed.get())
                class="mt-3 border-t border-border/60 pt-3"
            >
                <div class="grid gap-3 lg:grid-cols-2">
                    form_field(
                        control_id: name_id.clone(),
                        label_text: "Name",
                        input(
                            attrs: attributes! {
                                type="text"
                                id=(name_id)
                                name=(format!("targets[{index}][name]"))
                                value=(target.name.clone())
                                placeholder=(kind.default_target_name())
                                required=(kind == TargetPlatformKind::Generic)
                            }
                        )
                    )
                    form_field(
                        control_id: public_url_id.clone(),
                        label_text: "Viewer URL (Optional)",
                        input(
                            attrs: attributes! {
                                type="url"
                                id=(public_url_id)
                                name=(format!("targets[{index}][public_url]"))
                                value=(target.public_url.clone().unwrap_or_default())
                                placeholder=(target
                                    .platform
                                    .default_public_url()
                                    .unwrap_or_else(
                                        || kind.public_url_placeholder().to_string(),
                                    ))
                            }
                        )
                    )

                    form_field(
                        control_id: url_id.clone(),
                        label_text: "Stream URL",
                        input(
                            attrs: attributes! {
                                type="url"
                                id=(url_id)
                                name=(format!("targets[{index}][url]"))
                                value=(target.url.clone())
                                placeholder=(kind.rtmp_url_placeholder())
                            }
                        )
                    )
                    form_field(
                        control_id: key_id.clone(),
                        label_text: "Stream Key",
                        secret_input(
                            control_id: key_id,
                            attrs: attributes! {
                                name=(format!("targets[{index}][stream_key]"))
                                value=""
                                autocomplete="new-password"
                                placeholder=(if target.stream_key.is_empty() {
                                    "Optional when already included in the RTMP URL".to_string()
                                } else {
                                    "••••••••••••••••••••••••".to_string(

                                    )
                                })
                            }
                        )
                    )
                </div>
                target_platform_fields(index: index, platform: target.platform.clone())
            </div>
        </div>
    })
}

#[component]
async fn target_platform_fields(
    cx: &Cx,
    index: usize,
    platform: TargetPlatform,
) -> Result<impl View> {
    let section_class = "mt-3 grid gap-3 border-t border-border/60 pt-3 lg:grid-cols-2";

    Ok(match platform {
        TargetPlatform::Generic => view! {}.boxed(),
        TargetPlatform::Twitch {
            channel,
            client_id,
            client_secret,
        } => view! {
            <div class=(section_class)>
                form_field(
                    control_id: format!("target_{index}_twitch_channel"),
                    label_text: "Twitch Channel",
                    input(
                        attrs: attributes! {
                            id=(format!("target_{index}_twitch_channel"))
                            name=(format!("targets[{index}][platform][channel]"))
                            value=(channel.unwrap_or_default())
                            placeholder="channel_name"
                        }
                    )
                )
                form_field(
                    control_id: format!("target_{index}_twitch_client_id"),
                    label_text: "Twitch Client ID",
                    input(
                        attrs: attributes! {
                            id=(format!("target_{index}_twitch_client_id"))
                            name=(format!("targets[{index}][platform][client_id]"))
                            value=(client_id.unwrap_or_default())
                            placeholder="Twitch app Client ID"
                        }
                    )
                )
                clearable_secret_field(
                    control_id: format!("target_{index}_twitch_client_secret"),
                    name: format!("targets[{index}][platform][client_secret]"),
                    label_text: "Twitch Client Secret",
                    empty_placeholder: "Required for OAuth & stream info",
                    value: client_secret.unwrap_or_default()
                )
            </div>
        }
        .boxed(),
        TargetPlatform::YouTube {
            client_id,
            client_secret,
            api_key,
            live_chat_id,
            video_id,
            channel_id,
            min_poll_interval_secs,
            adaptive_polling,
            ..
        } => view! {
            <div class=(section_class)>
                form_field(
                    control_id: format!("target_{index}_yt_client_id"),
                    label_text: "Google OAuth Client ID",
                    input(
                        attrs: attributes! {
                            id=(format!("target_{index}_yt_client_id"))
                            name=(format!("targets[{index}][platform][client_id]"))
                            value=(client_id.unwrap_or_default())
                            placeholder="xxx.apps.googleusercontent.com"
                        }
                    )
                )
                clearable_secret_field(
                    control_id: format!("target_{index}_yt_client_secret"),
                    name: format!("targets[{index}][platform][client_secret]"),
                    label_text: "Google OAuth Client Secret",
                    empty_placeholder: "Required for OAuth & stream info",
                    value: client_secret.unwrap_or_default()
                )
                clearable_secret_field(
                    control_id: format!("target_{index}_yt_api_key"),
                    name: format!("targets[{index}][platform][api_key]"),
                    label_text: "YouTube API Key (Optional)",
                    empty_placeholder: "Not configured",
                    value: api_key.unwrap_or_default()
                )
                form_field(
                    control_id: format!("target_{index}_yt_channel_id"),
                    label_text: "YouTube Channel Handle or ID",
                    input(
                        attrs: attributes! {
                            id=(format!("target_{index}_yt_channel_id"))
                            name=(format!("targets[{index}][platform][channel_id]"))
                            value=(channel_id.unwrap_or_default())
                            placeholder="@handle or UC..."
                        }
                    )
                )
                form_field(
                    control_id: format!("target_{index}_yt_video_id"),
                    label_text: "YouTube Video ID (Optional)",
                    input(
                        attrs: attributes! {
                            id=(format!("target_{index}_yt_video_id"))
                            name=(format!("targets[{index}][platform][video_id]"))
                            value=(video_id.unwrap_or_default())
                        }
                    )
                )
                form_field(
                    control_id: format!("target_{index}_yt_live_chat_id"),
                    label_text: "YouTube Live Chat ID (Optional)",
                    input(
                        attrs: attributes! {
                            id=(format!("target_{index}_yt_live_chat_id"))
                            name=(format!("targets[{index}][platform][live_chat_id]"))
                            value=(live_chat_id.unwrap_or_default())
                        }
                    )
                )
                form_field(
                    control_id: format!("target_{index}_yt_min_poll"),
                    label_text: "Min Poll Interval (seconds)",
                    input(
                        attrs: attributes! {
                            type="number"
                            min="1"
                            class="max-w-28"
                            id=(format!("target_{index}_yt_min_poll"))
                            name=(format!(
                                "targets[{index}][platform][min_poll_interval_secs]",
                            ))
                            value=(min_poll_interval_secs.to_string())
                        }
                    )
                )
                <div class="flex items-center">
                    switch_field(
                        control_id: format!("target_{index}_yt_adaptive_polling"),
                        name: format!("targets[{index}][platform][adaptive_polling]"),
                        label_text: "Slow down polling when chat is quiet",
                        checked: adaptive_polling
                    )
                </div>
            </div>
        }
        .boxed(),
        TargetPlatform::Kick {
            client_id,
            client_secret,
            channel,
            ..
        } => view! {
            <div class=(section_class)>
                form_field(
                    control_id: format!("target_{index}_kick_channel"),
                    label_text: "Kick Channel",
                    input(
                        attrs: attributes! {
                            id=(format!("target_{index}_kick_channel"))
                            name=(format!("targets[{index}][platform][channel]"))
                            value=(channel.unwrap_or_default())
                            placeholder="channel-name"
                        }
                    )
                )
                form_field(
                    control_id: format!("target_{index}_kick_client_id"),
                    label_text: "Kick Client ID",
                    input(
                        attrs: attributes! {
                            id=(format!("target_{index}_kick_client_id"))
                            name=(format!("targets[{index}][platform][client_id]"))
                            value=(client_id.unwrap_or_default())
                        }
                    )
                )
                clearable_secret_field(
                    control_id: format!("target_{index}_kick_client_secret"),
                    name: format!("targets[{index}][platform][client_secret]"),
                    label_text: "Kick Client Secret",
                    empty_placeholder: "Required for OAuth & webhooks",
                    value: client_secret.unwrap_or_default()
                )
            </div>
        }
        .boxed(),
        TargetPlatform::X {
            api_key,
            api_secret,
            client_id,
            client_secret,
            ..
        } => view! {
            <div class=(section_class)>
                clearable_secret_field(
                    control_id: format!("target_{index}_x_client_id"),
                    name: format!("targets[{index}][platform][client_id]"),
                    label_text: "X OAuth Client ID",
                    empty_placeholder: "Required for OAuth & stream info",
                    value: client_id.unwrap_or_default()
                )
                clearable_secret_field(
                    control_id: format!("target_{index}_x_client_secret"),
                    name: format!("targets[{index}][platform][client_secret]"),
                    label_text: "X OAuth Client Secret",
                    empty_placeholder: "Required for OAuth & stream info",
                    value: client_secret.unwrap_or_default()
                )
                clearable_secret_field(
                    control_id: format!("target_{index}_x_api_key"),
                    name: format!("targets[{index}][platform][api_key]"),
                    label_text: "X API Key (Optional)",
                    empty_placeholder: "Not configured",
                    value: api_key.unwrap_or_default()
                )
                clearable_secret_field(
                    control_id: format!("target_{index}_x_api_secret"),
                    name: format!("targets[{index}][platform][api_secret]"),
                    label_text: "X API Secret (Webhooks)",
                    empty_placeholder: "Required for webhook verification",
                    value: api_secret.unwrap_or_default()
                )
            </div>
        }
        .boxed(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn render_target(target: TargetConfig) -> String {
        render_target_with_oauth(target, None).await
    }

    async fn render_target_with_oauth(
        target: TargetConfig,
        oauth_status: Option<OAuthConnectionStatus>,
    ) -> String {
        let cx = Cx::default();
        let cx = &cx;
        let v = view! {
            target_item(
                index: 0,
                target: target,
                oauth_status: oauth_status,
                groups: Vec::new()
            )
        }
        .boxed();
        Box::pin(v.single())
            .await
            .expect("render target_item")
            .render(cx)
    }

    fn make_target(kind: TargetPlatformKind) -> TargetConfig {
        TargetConfig {
            id: format!("target-{}", kind.as_str()),
            name: kind.default_target_name().into(),
            url: kind.default_rtmp_url().into(),
            stream_key: String::new(),
            public_url: None,
            enabled: true,
            group_id: None,
            platform: kind.default_platform(),
        }
    }

    #[tokio::test]
    async fn platform_targets_render_matching_branding_and_icons() {
        let mut twitch = make_target(TargetPlatformKind::Twitch);
        twitch.platform = TargetPlatform::Twitch {
            channel: Some("mychannel".into()),
            client_id: Some("cid".into()),
            client_secret: Some("csec".into()),
        };
        let twitch_html = render_target(twitch).await;
        assert!(twitch_html.contains("data-platform=\"twitch\""));
        assert!(twitch_html.contains("#9146ff"));
        assert!(twitch_html.contains("M21 2H3v16h5v4l4-4h5l4-4V2Z"));
        assert!(twitch_html.contains("CONNECT OAUTH"));

        let yt_html = render_target(make_target(TargetPlatformKind::YouTube)).await;
        assert!(yt_html.contains("data-platform=\"youtube\""));
        assert!(yt_html.contains("#ff0033"));
        assert!(yt_html.contains("m10 15 5-3-5-3v6Z"));

        let kick_html = render_target(make_target(TargetPlatformKind::Kick)).await;
        assert!(kick_html.contains("data-platform=\"kick\""));
        assert!(kick_html.contains("#53fc18"));
        assert!(kick_html.contains("M4 3h5v7.2L16.2 3H22l-8.5 9 8.5 9h-5.8L9 13.7V21H4V3Z"));

        let x_html = render_target(make_target(TargetPlatformKind::X)).await;
        assert!(x_html.contains("data-platform=\"x\""));
        assert!(x_html.contains("bg-black text-white"));
        assert!(x_html.contains("X Live"));
        assert!(!x_html.contains("Twitter"));
        assert!(x_html.contains("M21.742 21.75"));

        let generic_html = render_target(make_target(TargetPlatformKind::Generic)).await;
        assert!(generic_html.contains("data-platform=\"generic\""));
        assert!(generic_html.contains("<circle"));
    }

    #[tokio::test]
    async fn target_item_is_collapsed_by_default_with_visible_lower_row_and_integrated_oauth_button()
     {
        let mut twitch = make_target(TargetPlatformKind::Twitch);
        twitch.platform = TargetPlatform::Twitch {
            channel: Some("mychannel".into()),
            client_id: Some("cid".into()),
            client_secret: Some("csec".into()),
        };

        let disconnected_html = render_target(twitch.clone()).await;
        assert!(disconnected_html.contains("data-target-details"));
        assert!(disconnected_html.contains("aria-expanded=\"false\""));
        assert!(disconnected_html.contains("▸"));
        assert!(disconnected_html.contains("CONNECT OAUTH"));
        assert!(!disconnected_html.contains("OAuth connected"));
        assert!(!disconnected_html.contains("Disconnect OAuth"));

        let connected_html = render_target_with_oauth(
            twitch,
            Some(OAuthConnectionStatus {
                target_id: "target-twitch".into(),
                platform: "twitch".into(),
                connected: true,
                account_id: "123".into(),
                account_name: "streamer".into(),
                expires_at: 0,
                scopes: String::new(),
            }),
        )
        .await;
        assert!(connected_html.contains("CONNECTED"));
        assert!(connected_html.contains("DISCONNECT"));
        assert!(!connected_html.contains("OAuth connected"));
        assert!(!connected_html.contains("Disconnect OAuth"));
    }
}
