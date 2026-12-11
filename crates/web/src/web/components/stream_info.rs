use crate::web::components::platform_style::{platform_icon, platform_style};
use crate::web::components::ui::button::{ButtonSize, ButtonVariant, button_variants};
use crate::web::components::ui::card::{card, card_content, card_header};
use crate::web::components::ui::form::form_field;
use crate::web::components::ui::input::input;
use rtmp_core::config::TargetPlatformKind;
use rtmp_core::platforms::platform_client;
use rtmp_core::server::state::AppHandle;
use std::collections::HashMap;
use topcoat::{
    Result,
    context::{Cx, context},
    runtime::{Event, Signal, procedure, signal},
    view::{View, attributes, component, view},
};

#[procedure]
async fn search_categories_proc(cx: &Cx, target_id: String, query: String) -> Result<String> {
    let app: &AppHandle = context(cx);
    match app.search_target_categories(&target_id, &query).await {
        Ok(list) if list.is_empty() => Ok("No matching categories found.".to_string()),
        Ok(list) => Ok(list
            .into_iter()
            .take(10)
            .map(|c| format!("{} ({})", c.name, c.id))
            .collect::<Vec<_>>()
            .join(" · ")),
        Err(error) => Ok(format!("Error: {error:#}")),
    }
}

#[procedure]
async fn update_all_titles_proc(cx: &Cx, title: String) -> Result<String> {
    let app: &AppHandle = context(cx);
    let title = (!title.trim().is_empty()).then(|| title.trim().to_string());
    let results = app.update_stream_info(title, &HashMap::new(), None).await;
    if results.is_empty() {
        return Ok("No connected platforms to update.".to_string());
    }
    Ok(results
        .into_iter()
        .map(|r| {
            let status = if r.ok { "OK" } else { "ERR" };
            format!(
                "[{status}] {} ({}): {}",
                r.target_name,
                r.platform.display_name(),
                r.detail
            )
        })
        .collect::<Vec<_>>()
        .join(" | "))
}

#[procedure]
async fn update_single_target_info_proc(
    cx: &Cx,
    target_id: String,
    title: String,
    category_id: String,
) -> Result<String> {
    let app: &AppHandle = context(cx);
    let title = (!title.trim().is_empty()).then(|| title.trim().to_string());
    let mut categories = HashMap::new();
    if !category_id.trim().is_empty() {
        categories.insert(target_id.clone(), category_id.trim().to_string());
    }
    let ids = [target_id];
    let results = app.update_stream_info(title, &categories, Some(&ids)).await;
    match results.into_iter().next() {
        Some(r) => {
            let status = if r.ok { "OK" } else { "ERR" };
            Ok(format!("[{status}] {}", r.detail))
        }
        None => Ok("Target is not connected via OAuth.".to_string()),
    }
}

#[component]
pub async fn stream_info_panel(cx: &Cx) -> Result<impl View> {
    let app: &AppHandle = context(cx);
    let config = app.config.get();
    let statuses = app.oauth.list_statuses().await.unwrap_or_default();

    let connected_targets: Vec<_> = config
        .targets
        .iter()
        .filter(|t| {
            platform_client(t.platform.kind()).is_some()
                && statuses.get(&t.id).is_some_and(|s| s.connected)
        })
        .map(|t| {
            let supports_categories = platform_client(t.platform.kind())
                .is_some_and(|client| client.supports_categories());
            (
                t.id.clone(),
                t.name.clone(),
                t.platform.kind(),
                supports_categories,
            )
        })
        .collect();

    let has_connected = !connected_targets.is_empty();
    let title = signal(cx, String::new);
    let submitting = signal(cx, || false);
    let summary = signal(cx, String::new);
    let primary_btn = button_variants(ButtonVariant::Primary, ButtonSize::Md);

    Ok(view! {
        if has_connected {
            card(
                attrs: attributes! { class="mb-4" },
                card_header(
                    <span class="hud-label text-foreground">
                        "STREAM INFORMATION // CONNECTED PLATFORMS"
                    </span>
                )
                card_content(
                    attrs: attributes! { class="pt-4 grid gap-4" },
                    <div class="flex flex-col gap-3 sm:flex-row sm:items-end">
                        <div class="min-w-0 flex-1">
                            form_field(
                                control_id: "stream_info_title",
                                label_text: "Stream Title",
                                input(
                                    attrs: attributes! {
                                        id="stream_info_title"
                                        type="text"
                                        placeholder="Enter stream title to push to connected platforms"
                                        :value=$(title.get())
                                        @input=$(move |event: Event| title.set(event.target.value))
                                    }
                                )
                            )
                        </div>
                        <button
                            type="button"
                            class=(primary_btn)
                            :disabled=$(submitting.get())
                            @click=$(async move |_event: Event| {
                                submitting.set(true);
                                let res = update_all_titles_proc(title.get()).await;
                                summary.set(res);
                                submitting.set(false);
                            })
                        >
                            $(if submitting.get() {
                                "Updating..."
                            } else {
                                "Push Title to All"
                            })
                        </button>
                    </div>
                    <p
                        :hidden=$(summary.get().is_empty())
                        class="rounded-sm border border-border bg-background/60 px-3 py-2 font-mono text-xs text-foreground"
                    >
                        $(summary.get())
                    </p>
                    <div class="grid gap-3 md:grid-cols-2">
                        #[key(tid.clone())]
                        for (tid, tname, tplatform, supports_categories) in connected_targets {
                            if supports_categories {
                                target_category_picker(
                                    target_id: tid,
                                    target_name: tname,
                                    platform_kind: tplatform,
                                    shared_title: title.clone()
                                )
                            }
                        }
                    </div>
                )
            )
        }
    })
}

#[component]
async fn target_category_picker(
    cx: &Cx,
    target_id: String,
    target_name: String,
    platform_kind: TargetPlatformKind,
    shared_title: Signal<String>,
) -> Result<impl View> {
    let query = signal(cx, String::new);
    let category_id = signal(cx, String::new);
    let searching = signal(cx, || false);
    let updating = signal(cx, || false);
    let matches_text = signal(cx, String::new);
    let status_text = signal(cx, String::new);
    let secondary_btn = button_variants(ButtonVariant::Secondary, ButtonSize::Md);
    let outline_btn = button_variants(ButtonVariant::Outline, ButtonSize::Md);
    let search_target_id = target_id.clone();
    let update_target_id = target_id.clone();
    let style = platform_style(platform_kind);
    let platform_name = platform_kind.display_name();

    Ok(view! {
        <div
            data-platform=(platform_kind.as_str())
            class="grid gap-2 rounded-sm border border-border bg-background/40 p-3 transition-colors hover:border-white/15 hover:bg-white/[0.02] focus-within:border-white/20 focus-within:bg-white/[0.03]"
        >
            <div class="flex flex-wrap items-center gap-2">
                <span
                    class=(format!(
                        "inline-flex items-center gap-1.5 rounded-sm border px-2 py-0.5 font-mono text-[11px] font-semibold tracking-wider uppercase {}",
                        style.badge_class,
                    ))
                >
                    <span class=(style.icon_color)>
                        platform_icon(kind: platform_kind, size: 13)
                    </span>
                    <span>(platform_name)</span>
                </span>
                <span class="hud-label text-foreground">
                    (format!("{target_name} Category"))
                </span>
            </div>
            <div class="flex gap-2">
                input(
                    attrs: attributes! {
                        type="text"
                        placeholder="Search categories..."
                        :value=$(query.get())
                        @input=$(move |event: Event| query.set(event.target.value))
                    }
                )
                <button
                    type="button"
                    class=(secondary_btn)
                    :disabled=$(searching.get())
                    @click=$(async move |_event: Event| {
                        searching.set(true);
                        let res = search_categories_proc(
                            search_target_id.clone(),
                            query.get(),
                        ).await;
                        matches_text.set(res);
                        searching.set(false);
                    })
                >
                    "Search"
                </button>
            </div>
            <p
                :hidden=$(matches_text.get().is_empty())
                class="font-mono text-[11px] text-muted-foreground break-words"
            >
                $(matches_text.get())
            </p>
            <div class="flex gap-2">
                input(
                    attrs: attributes! {
                        type="text"
                        placeholder="Category ID (e.g. 509658)"
                        :value=$(category_id.get())
                        @input=$(move |event: Event| category_id.set(event.target.value))
                    }
                )
                <button
                    type="button"
                    class=(outline_btn)
                    :disabled=$(updating.get())
                    @click=$(async move |_event: Event| {
                        updating.set(true);
                        let res = update_single_target_info_proc(
                            update_target_id.clone(),
                            shared_title.get(),
                            category_id.get(),
                        ).await;
                        status_text.set(res);
                        updating.set(false);
                    })
                >
                    "Update"
                </button>
            </div>
            <p
                :hidden=$(status_text.get().is_empty())
                class="font-mono text-xs text-signal"
            >
                $(status_text.get())
            </p>
        </div>
    })
}
