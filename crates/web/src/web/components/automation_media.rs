use super::ui::{
    button::{ButtonSize, ButtonVariant, button_variants},
    card::{card, card_content, card_header, card_title},
    confirm_delete::confirm_delete,
};
use rtmp_core::{chat::automations::alerts, server::state::AppHandle};
use topcoat::{
    Result,
    context::{Cx, context},
    view::{View, attributes, component, view},
};

#[component]
pub async fn automation_media(cx: &Cx) -> Result<impl View> {
    let app: &AppHandle = context(cx);
    let library = alerts::list(app.config.database())
        .await
        .map_err(topcoat::Error::from_anyhow)?;
    let count = library.len();
    let overlay_url = format!(
        "/overlay/alerts?key={}",
        app.config.get().web_auth.overlay_token
    );
    let outline = button_variants(ButtonVariant::Outline, ButtonSize::Md);
    let primary = button_variants(ButtonVariant::Primary, ButtonSize::Md);
    Ok(view! {
        <section
            id="automation-media"
            class="pb-4"
            aria-label="Media"
            data-media-library=""
        >
            card(
                card_header(
                    <div class="flex flex-wrap items-center justify-between gap-3 pb-3">
                        <div class="flex items-center gap-3">
                            card_title("capacity used")
                            <span class="font-mono text-[10px] text-muted-foreground">
                                (format!("{count} / 100"))
                            </span>
                        </div>
                        <div class="flex flex-wrap items-center gap-2">
                            <a
                                href=(overlay_url.clone())
                                target="_blank"
                                rel="noopener"
                                class=(outline.clone())
                            >
                                "OBS overlay ↗"
                            </a>
                            <form
                                method="post"
                                action="/api/alerts/media"
                                enctype="multipart/form-data"
                                data-media-form=""
                            >
                                <label class=(primary.clone()) for="alert-media-upload">
                                    "Upload"
                                </label>
                                <input
                                    id="alert-media-upload"
                                    aria-label="Upload alert media"
                                    class="sr-only"
                                    type="file"
                                    name="media"
                                    required="required"
                                    accept=".png,.gif,.jpg,.jpeg,.webp,.mp4,.mp3,.wav,.ogg"
                                />
                            </form>
                        </div>
                    </div>
                )
                card_content(
                    <p class="mb-4 text-xs text-muted-foreground">
                        "Supported formats: PNG, GIF, JPEG, WebP, MP4, MP3, WAV or Ogg · Size limit: 10 MiB"
                    </p>
                    <p class="mb-4 text-xs text-muted-foreground">
                        "Set the OBS browser source to your stream canvas size. Choose Position on an image or video to drag and size it on a 16:9 canvas, then copy the generated script. Coordinates remain percentages of the canvas."
                    </p>
                    <section
                        data-position-editor=""
                        class="mb-4 hidden rounded-sm border border-border bg-background/40 p-3"
                        aria-label="Alert media position editor"
                    >
                        <div class="mb-3 flex flex-wrap items-center justify-between gap-2">
                            <p data-editor-title="" class="min-w-0 truncate text-sm font-medium"></p>
                            <button type="button" data-editor-close="" class=(outline.clone())>"Close editor"</button>
                        </div>
                        <div class="grid gap-4 lg:grid-cols-[minmax(0,1fr)_16rem]">
                        <div class="relative mx-auto w-full max-w-3xl overflow-hidden rounded-sm border border-white/20 bg-black" data-editor-canvas="" style="aspect-ratio:16/9;touch-action:none;background-image:linear-gradient(rgba(255,255,255,.08) 1px,transparent 1px),linear-gradient(90deg,rgba(255,255,255,.08) 1px,transparent 1px),linear-gradient(rgba(255,255,255,.18) 1px,transparent 1px),linear-gradient(90deg,rgba(255,255,255,.18) 1px,transparent 1px);background-size:10% 10%,10% 10%,50% 50%,50% 50%">
                                <div data-editor-media="" class="absolute flex cursor-move items-center justify-center overflow-hidden border-2 border-signal bg-signal/10" style="left:37.5%;top:35%;width:25%;height:30%;touch-action:none">
                                    <img data-editor-image="" class="h-full w-full object-contain pointer-events-none" alt="" />
                                    <video data-editor-video="" class="hidden h-full w-full object-contain pointer-events-none" muted="muted" playsinline="playsinline" preload="metadata"></video>
                                    <span data-editor-handle="" class="absolute bottom-0 right-0 h-4 w-4 cursor-nwse-resize border-l-2 border-t-2 border-white bg-signal"></span>
                                </div>
                            </div>
                            <div class="flex flex-col gap-3">
                                <label class="flex flex-col gap-1 text-xs text-muted-foreground">"Width (%)"
                                    <input data-editor-width="" type="number" min="1" max="100" step="1" value="25" class="h-9 rounded-sm border border-input bg-background px-2 text-sm text-foreground" />
                                </label>
                                <label class="flex flex-col gap-1 text-xs text-muted-foreground">"Height (%)"
                                    <input data-editor-height="" type="number" min="1" max="100" step="1" value="30" class="h-9 rounded-sm border border-input bg-background px-2 text-sm text-foreground" />
                                </label>
                                <p data-editor-values="" class="font-mono text-xs text-muted-foreground"></p>
                                <pre data-editor-snippet="" class="overflow-x-auto whitespace-pre-wrap rounded-sm border border-border bg-black/30 p-2 text-[11px]"></pre>
                                <button type="button" data-editor-copy="" class=(primary.clone())>"Copy script"</button>
                                <p data-editor-status="" role="status" class="min-h-4 text-xs text-muted-foreground"></p>
                                <p class="text-[11px] text-muted-foreground">"Drag the item to move it. Drag its lower-right handle to resize. Edges snap to the canvas."</p>
                            </div>
                        </div>
                    </section>
                    <p
                        data-media-status=""
                        role="status"
                        class="mb-3 hidden text-sm text-muted-foreground"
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
                                let visual = image || video;
                                let url = format!("/api/alerts/media?name={}", media.name);
                                let snippet = format!(
                                    "overlay.show(#{{ {}: \"{}\", position: #{{x: 0, y: 0, width: 50, height: 50}}, duration_ms: 8000 }});",
                                    if image {
                                        "image"
                                    } else if video {
                                        "video"
                                    } else {
                                        "sound"
                                    },
                                    media.name,
                                );
                                <article
                                    class="flex min-w-0 flex-col overflow-hidden rounded-sm border border-border bg-background/40"
                                    data-media-item=""
                                    data-media-name=(media.name.clone())
                                    data-media-url=(url.clone())
                                    data-media-type=(if image { "image" } else if video { "video" } else { "sound" })
                                    data-media-visual=(if visual { "true" } else { "false" })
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
                                                aria-label=(format!("Preview {}", media.name))
                                                src=(url)
                                                class="max-h-full max-w-full"
                                            ></video>
                                        } else {
                                            <div
                                                class="flex w-full min-w-0 flex-col items-center gap-3"
                                            >
                                                <span
                                                    class="font-mono text-[10px] tracking-[0.16em] text-muted-foreground uppercase"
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
                                                class="truncate font-mono text-xs"
                                                title=(media.name.clone())
                                            >
                                                (media.name.clone())
                                            </p>
                                            <p
                                                class="mt-1 font-mono text-[10px] text-muted-foreground"
                                            >
                                                (media.content_type)
                                            </p>
                                        </div>
                                        <div
                                            class="flex flex-wrap items-center justify-between gap-2"
                                        >
                                            if visual {
                                                <button
                                                    type="button"
                                                    data-edit-position=""
                                                    class=(outline.clone())
                                                >
                                                    "Position"
                                                </button>
                                            }
                                            <form
                                                method="post"
                                                action=(format!(
                                                    "/api/alerts/media/repeats?name={}&allow={}",
                                                    media.name,
                                                    !media.allow_repeats,
                                                ))
                                                data-media-form=""
                                            >
                                                <button
                                                    type="submit"
                                                    class=(outline.clone())
                                                    aria-label=(format!(
                                                        "{} repeats for {}",
                                                        if media.allow_repeats { "Disable" } else { "Allow" },
                                                        media.name,
                                                    ))
                                                >
                                                    (if media.allow_repeats {
                                                        "Repeats allowed"
                                                    } else {
                                                        "Repeats blocked"
                                                    })
                                                </button>
                                            </form>
                                            <button
                                                type="button"
                                                data-copy-script=(snippet)
                                                class=(outline.clone())
                                            >
                                                "Copy script"
                                            </button>
                                            <form
                                                method="post"
                                                action=(format!(
                                                    "/api/alerts/media/delete?name={}",
                                                    media.name,
                                                ))
                                                data-media-form=""
                                            >
                                                confirm_delete(attrs: attributes! { type="submit" })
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
