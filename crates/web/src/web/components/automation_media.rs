use super::ui::{
    button::{ButtonSize, ButtonVariant, button_variants},
    card::{card, card_content, card_header},
    confirm_delete::confirm_delete,
};
use rtmp_core::{chat::automations::alerts, server::state::AppHandle};
use topcoat::{
    Result,
    context::{Cx, context},
    view::{View, attributes, class, component, view},
};

#[component]
pub async fn automation_media(cx: &Cx) -> Result<impl View> {
    let app: &AppHandle = context(cx);
    let mut library = alerts::list(app.config.database())
        .await
        .map_err(topcoat::Error::from_anyhow)?;
    library.sort_by(|a, b| a.name.cmp(&b.name));
    let outline = button_variants(ButtonVariant::Outline, ButtonSize::Md);
    Ok(view! {
        <section
            id="automation-media"
            class="pb-4"
            aria-label="Media"
            data-media-library=""
        >
            card(
                card_header(
                    <div class="pb-3">
                        <form
                            method="post"
                            action="/api/alerts/media"
                            enctype="multipart/form-data"
                            data-media-form=""
                            class="relative"
                        >
                            <input
                                id="alert-media-upload"
                                aria-label="Upload alert media"
                                aria-describedby="alert-media-upload-hint"
                                class="peer/upload-input sr-only"
                                type="file"
                                name="media"
                                required="required"
                                accept=".png,.gif,.jpg,.jpeg,.webp,.mp4,.mp3,.wav,.ogg"
                            />
                            <label
                                class=(class!(
                                    outline.clone(),
                                    "peer/upload peer-focus-visible/upload-input:ring-2 peer-focus-visible/upload-input:ring-ring",
                                ))
                                for="alert-media-upload"
                            >
                                "Upload"
                            </label>
                            <span
                                id="alert-media-upload-hint"
                                role="tooltip"
                                class="pointer-events-none absolute top-full left-0 z-20 mt-1.5 hidden w-72 max-w-full whitespace-normal text-pretty rounded-sm border border-border bg-panel px-2.5 py-1.5 font-sans text-xs leading-relaxed text-muted-foreground shadow-lg peer-hover/upload:block peer-focus-visible/upload-input:block"
                            >
                                "Supported formats: PNG, GIF, JPEG, WebP, MP4, MP3, WAV or Ogg · Size limit: 10 MiB"
                            </span>
                        </form>
                    </div>
                )
                card_content(
                    <p
                        data-media-status=""
                        role="status"
                        class="mb-3 hidden text-xs text-muted-foreground"
                    ></p>
                    if library.is_empty() {
                        <div
                            class="flex flex-col items-center justify-center gap-2 rounded-sm border border-dashed border-border bg-white/[0.02] px-5 py-8 text-center"
                        >
                            <p class="text-sm font-medium">"No files yet"</p>
                        </div>
                    } else {
                        <div
                            class="grid grid-cols-1 gap-3 sm:grid-cols-2 lg:grid-cols-4"
                        >
                            #[key(media.name)]
                            for media in library {
                                let image = media.content_type.starts_with("image/");
                                let video = media.content_type.starts_with("video/");
                                let kind = if image {
                                    "image"
                                } else if video {
                                    "video"
                                } else {
                                    "sound"
                                };
                                let url = format!("/api/alerts/media?name={}", media.name);
                                <article
                                    class="flex min-w-0 flex-col overflow-hidden rounded-sm border border-border bg-background/40"
                                >
                                    <div
                                        class="flex h-36 items-center justify-center overflow-hidden bg-white/[0.03] p-3"
                                    >
                                        if image {
                                            <img
                                                src=(url)
                                                alt=(media.name.clone())
                                                loading="lazy"
                                                class="max-h-full max-w-full object-contain"
                                            />
                                        } else if video {
                                            <video
                                                controls="controls"
                                                preload="metadata"
                                                playsinline="playsinline"
                                                aria-label=(format!("Preview {}", media.name))
                                                data-media-preview-src=(format!("{url}#t=0.1"))
                                                class="h-full w-full object-contain"
                                            ></video>
                                        } else {
                                            <div
                                                class="flex w-full min-w-0 flex-col items-center gap-3"
                                            >
                                                <span
                                                    class="font-mono text-xs tracking-[0.16em] text-muted-foreground uppercase"
                                                >
                                                    "Sound"
                                                </span>
                                                <audio
                                                    style="color-scheme:dark"
                                                    controls="controls"
                                                    preload="none"
                                                    aria-label=(format!("Preview {}", media.name))
                                                    src=(url)
                                                    class="h-8 w-full min-w-0"
                                                ></audio>
                                            </div>
                                        }
                                    </div>
                                    <div
                                        class="flex flex-col gap-3 border-t border-border p-3"
                                    >
                                        <div class="min-w-0">
                                            <p
                                                class="truncate font-mono text-sm"
                                                title=(media.name.clone())
                                            >
                                                (media.name.clone())
                                            </p>
                                            <p class="mt-1 font-mono text-xs text-muted-foreground">
                                                (media.content_type)
                                            </p>
                                        </div>
                                        <button
                                            type="button"
                                            data-media-choice=""
                                            data-name=(&media.name)
                                            data-kind=(kind)
                                            aria-label=(format!("Select {}", media.name))
                                            class=(class!(outline.clone(), "group-data-[mode=manage]:hidden"))
                                        >
                                            "Select"
                                        </button>
                                        <div
                                            class="flex items-center gap-1.5 group-data-[mode=insert]:hidden"
                                        >
                                            <form
                                                method="post"
                                                action=(format!(
                                                    "/api/alerts/media/repeats?name={}&allow={}",
                                                    media.name,
                                                    !media.allow_repeats,
                                                ))
                                                data-media-form=""
                                                class="flex"
                                            >
                                                <button
                                                    type="submit"
                                                    class="inline-flex size-8 items-center justify-center rounded-sm border border-border text-muted-foreground transition-colors hover:border-signal/50 hover:text-signal focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
                                                    aria-label=(format!(
                                                        "{} repeats for {}",
                                                        if media.allow_repeats { "Disable" } else { "Allow" },
                                                        media.name,
                                                    ))
                                                    title=(if media.allow_repeats {
                                                        "Disable repeats"
                                                    } else {
                                                        "Allow repeats"
                                                    })
                                                >
                                                    <svg
                                                        aria-hidden="true"
                                                        width="16"
                                                        height="16"
                                                        viewBox="0 0 24 24"
                                                        fill="none"
                                                        stroke="currentColor"
                                                        stroke-width="2"
                                                        stroke-linecap="round"
                                                        stroke-linejoin="round"
                                                    >
                                                        if media.allow_repeats {
                                                            <path d="M17 2l4 4-4 4" />
                                                            <path d="M3 11V9a3 3 0 0 1 3-3h15M7 22l-4-4 4-4" />
                                                            <path d="M21 13v2a3 3 0 0 1-3 3H3" />
                                                        } else {
                                                            <path
                                                                d="M17 2l4 4-4 4M3 11V9a3 3 0 0 1 3-3h15M7 22l-4-4 4-4M21 13v2a3 3 0 0 1-3 3H3"
                                                            />
                                                            <path d="M4 4l16 16" />
                                                        }
                                                    </svg>
                                                </button>
                                            </form>
                                            <form
                                                method="post"
                                                action=(format!(
                                                    "/api/alerts/media/delete?name={}",
                                                    media.name,
                                                ))
                                                data-media-form=""
                                                class="flex"
                                            >
                                                confirm_delete(
                                                    label: format!("Delete {}", media.name),
                                                    title: "Delete media",
                                                    attrs: attributes! {
                                                        type="submit"
                                                        data-delete-media=""
                                                        data-delete-label=(format!("Delete {}", media.name))
                                                    }
                                                )
                                            </form>
                                        </div>
                                    </div>
                                </article>
                            }
                        </div>
                    }
                )
            )
        </section>
    })
}

#[component]
pub async fn media_dialog(cx: &Cx) -> Result<impl View> {
    let outline = button_variants(ButtonVariant::Outline, ButtonSize::Md);
    let primary = button_variants(ButtonVariant::Primary, ButtonSize::Md);
    Ok(view! {
        <dialog
            id="event-media-dialog"
            data-mode="manage"
            aria-labelledby="event-media-title"
            class="group m-auto max-h-[90dvh] w-[min(56rem,calc(100%_-_2rem))] overflow-y-auto rounded-lg border border-border bg-panel p-4 text-foreground backdrop:bg-black/60 sm:p-6"
        >
            <div class="mb-3 flex items-center justify-between gap-2">
                <h2
                    id="event-media-title"
                    tabindex="-1"
                    class="hud-label font-semibold text-foreground"
                >
                    "Media library"
                </h2>
                <button type="button" data-media-close="" class=(outline.clone())>
                    "Close"
                </button>
            </div>
            <div data-media-grid="">automation_media()</div>
            <div data-editor-selection="" hidden="hidden">
                <div class="mb-3 flex items-center gap-2">
                    <button type="button" data-media-back="" class=(outline)>
                        "Back to media"
                    </button>
                    <p data-editor-name="" class="min-w-0 truncate text-sm font-medium"></p>
                </div>
                <div data-editor-preview="" hidden="hidden">
                    <div
                        class="relative mx-auto w-full max-w-3xl overflow-hidden rounded-sm ring-1 ring-white/20 bg-black"
                        data-editor-canvas=""
                        style="aspect-ratio:16/9;touch-action:none;background-image:linear-gradient(rgba(255,255,255,.08) 1px,transparent 1px),linear-gradient(90deg,rgba(255,255,255,.08) 1px,transparent 1px),linear-gradient(rgba(255,255,255,.18) 1px,transparent 1px),linear-gradient(90deg,rgba(255,255,255,.18) 1px,transparent 1px);background-size:10% 10%,10% 10%,50% 50%,50% 50%"
                    >
                        <div
                            data-editor-media=""
                            class="absolute flex cursor-move items-center justify-center overflow-hidden border-2 border-signal bg-signal/10"
                            style="left:37%;top:35%;width:26%;height:30%;touch-action:none"
                        >
                            <img
                                data-editor-image=""
                                class="h-full w-full object-contain pointer-events-none"
                                alt=""
                            />
                            <video
                                data-editor-video=""
                                class="hidden h-full w-full object-contain pointer-events-none"
                                muted="muted"
                                playsinline="playsinline"
                                preload="metadata"
                            ></video>
                            <span
                                data-editor-handle=""
                                class="absolute bottom-0 right-0 h-4 w-4 cursor-nwse-resize border-l-2 border-t-2 border-white bg-signal"
                            ></span>
                        </div>
                    </div>
                    <p class="hud-description mt-2">
                        "Drag to move. Drag the lower-right handle to resize."
                    </p>
                </div>
                <audio
                    data-editor-audio=""
                    class="w-full"
                    controls="controls"
                    preload="none"
                    hidden="hidden"
                    aria-label="Preview audio"
                ></audio>
                <button
                    type="button"
                    data-editor-insert=""
                    class=(class!(primary, "mt-4 w-full"))
                >
                    "Insert into script"
                </button>
                <p
                    data-editor-status=""
                    role="status"
                    class="mt-2 text-xs text-destructive"
                    hidden="hidden"
                ></p>
            </div>
        </dialog>
    })
}
