use crate::web::components::ui::button::{ButtonSize, ButtonVariant, button_variants};
use topcoat::{
    Result,
    context::Cx,
    runtime::{Event, signal},
    view::{View, class, component, view},
};

#[component]
async fn ref_item(cx: &Cx, symbol: &'static str, description: &'static str) -> Result<impl View> {
    Ok(view! {
        <div
            class="grid grid-cols-1 gap-0.5 py-1.5 sm:grid-cols-[minmax(9.5rem,auto)_minmax(0,1fr)] sm:gap-x-3"
        >
            <dt class="font-mono text-xs text-foreground"><code>(symbol)</code></dt>
            <dd class="hud-description">(description)</dd>
        </div>
    })
}

#[component]
async fn code_block(cx: &Cx, code: &'static str) -> Result<impl View> {
    Ok(view! {
        <pre
            class="overflow-x-auto rounded-sm border border-border bg-black/70 p-2.5 font-mono text-[11px] leading-relaxed text-foreground"
        >
            <code>(code)</code>
        </pre>
    })
}

#[component]
pub async fn scripting_reference(cx: &Cx) -> Result<impl View> {
    let expanded = signal(cx, || true);
    let toggle_class = class!(
        button_variants(ButtonVariant::Outline, ButtonSize::Md),
        "lg:hidden",
    );
    Ok(view! {
        <aside id="scripting-reference" class="pb-4" aria-label="Scripting reference">
            <div class="hud-panel !gap-0">
                <div
                    class="flex items-center justify-between gap-3 border-b border-border px-4 py-3"
                >
                    <div class="flex items-center gap-2">
                        <h2 class="hud-label font-semibold text-foreground">
                            "Scripting reference"
                        </h2>
                        <span
                            class="rounded border border-border bg-white/5 px-1.5 py-0.5 font-mono text-[11px] tracking-[0.12em] text-muted-foreground uppercase"
                        >
                            "Rhai"
                        </span>
                    </div>
                    <a
                        class="hidden text-sm underline group-has-[[data-handler-editor]]/events:inline lg:!hidden"
                        href="#events-workspace"
                    >
                        "Back to editor"
                    </a>
                    <button
                        type="button"
                        class=(toggle_class)
                        aria-controls="scripting-reference-body"
                        :aria-expanded=$(if expanded.get() { "true" } else { "false" })
                        @click=$(move |_event: Event| expanded.set(!expanded.get()))
                    >
                        $(if expanded.get() { "Collapse" } else { "Expand" })
                    </button>
                </div>
                <div
                    id="scripting-reference-body"
                    :class=$(if expanded.get() {
                        "block divide-y divide-border"
                    } else {
                        "hidden divide-y divide-border lg:block"
                    })
                >
                    <section class="flex flex-col gap-2 px-4 py-3.5">
                        <h3 class="hud-label text-foreground">"Triggers & matching"</h3>
                        <dl class="divide-y divide-border/60">
                            ref_item(
                                symbol: "chat",
                                description: "Regex matched against trimmed chat messages (e.g. (?i)^!roll$). Runs only while Live. Can optionally hide handled messages from the inbox."
                            )
                            ref_item(
                                symbol: "webhook",
                                description: "JMESPath expression evaluated against webhook; runs when truthy (e.g. event_type == 'channel.followed' or `true`). Runs only while Live."
                            )
                            ref_item(
                                symbol: "internal",
                                description: "JMESPath expression evaluated against event; runs when truthy (e.g. type == 'stream.started'). Always active, including offline."
                            )
                        </dl>
                        <p class="hud-description">
                            "Matching enabled handlers run in creation order, once per event (deduplicated by ID)."
                        </p>
                    </section>

                    <section class="flex flex-col gap-3 px-4 py-3.5">
                        <h3 class="hud-label text-foreground">"Trigger inputs"</h3>

                        <div class="flex flex-col gap-1">
                            <p
                                class="font-mono text-[11px] font-medium tracking-[0.12em] text-signal uppercase"
                            >
                                "Chat"
                            </p>
                            <dl class="divide-y divide-border/60">
                                ref_item(
                                    symbol: "message.platform",
                                    description: "\"twitch\", \"youtube\", \"kick\", or \"x\"."
                                )
                                ref_item(
                                    symbol: "message.author / text / id",
                                    description: "Display name, trimmed message text, and platform message ID."
                                )
                                ref_item(
                                    symbol: "message.user_id",
                                    description: "Platform account ID, or \"\" if unavailable."
                                )
                                ref_item(
                                    symbol: "captures",
                                    description: "Array: captures[0] is the full regex match; captures[1..] are capture groups (\"\" if unmatched)."
                                )
                                ref_item(
                                    symbol: "viewer",
                                    description: "Persistent JSON object for this handler + platform account (64 KiB max). Writing requires a non-empty message.user_id."
                                )
                            </dl>
                        </div>

                        <div class="flex flex-col gap-1">
                            <p
                                class="font-mono text-[11px] font-medium tracking-[0.12em] text-info uppercase"
                            >
                                "Webhook"
                            </p>
                            <dl class="divide-y divide-border/60">
                                ref_item(
                                    symbol: "webhook.platform / id",
                                    description: "\"kick\", \"x\" (or \"webhook\" in tests); delivery ID or SHA-256 of body."
                                )
                                ref_item(
                                    symbol: "webhook.event_type",
                                    description: "Event type from header or JSON payload, or \"\"."
                                )
                                ref_item(
                                    symbol: "webhook.content_type",
                                    description: "Request Content-Type header, or \"\"."
                                )
                                ref_item(
                                    symbol: "webhook.headers",
                                    description: "Map of lowercased HTTP request headers."
                                )
                                ref_item(
                                    symbol: "webhook.body / payload",
                                    description: "Raw UTF-8 body string; parsed JSON value or () if not valid JSON."
                                )
                                ref_item(
                                    symbol: "matched",
                                    description: "Truthy value returned by the JMESPath expression."
                                )
                            </dl>
                        </div>

                        <div class="flex flex-col gap-1">
                            <p
                                class="font-mono text-[11px] font-medium tracking-[0.12em] text-warn uppercase"
                            >
                                "Internal events"
                            </p>
                            <dl class="divide-y divide-border/60">
                                ref_item(
                                    symbol: "event.type / id / matched",
                                    description: "Event type string, unique event ID, and truthy JMESPath match result."
                                )
                                ref_item(
                                    symbol: "stream.started",
                                    description: "event.targets — array of #{ name, public_url } for enabled RTMP targets."
                                )
                                ref_item(
                                    symbol: "stream.ended",
                                    description: "event.ended_at — Unix timestamp (seconds) when publishing stopped."
                                )
                                ref_item(
                                    symbol: "stream.inactive",
                                    description: "event.days (days since last stream) and event.last_ended_at (Unix seconds)."
                                )
                            </dl>
                        </div>
                    </section>

                    <section class="flex flex-col gap-2 px-4 py-3.5">
                        <h3 class="hud-label text-foreground">
                            "Globals, state & helpers"
                        </h3>
                        <dl class="divide-y divide-border/60">
                            ref_item(
                                symbol: "state",
                                description: "Persistent JSON object shared by this handler across runs (64 KiB max). Check keys with state.contains(\"key\")."
                            )
                            ref_item(
                                symbol: "vars.<name>",
                                description: "Read-only plain variables configured via the Variables button."
                            )
                            ref_item(
                                symbol: "secret.<name>",
                                description: "Read-only secret variables (write-only in UI; auto-redacted from logs, errors, and test previews). Check with secret.contains(\"name\")."
                            )
                            ref_item(
                                symbol: "now_ms",
                                description: "Current Unix timestamp in milliseconds (integer)."
                            )
                            ref_item(
                                symbol: "random_int(n)",
                                description: "Unbiased random integer from 1 through n (n >= 1)."
                            )
                        </dl>
                    </section>

                    <section class="flex flex-col gap-3 px-4 py-3.5">
                        <h3 class="hud-label text-foreground">"Actions"</h3>

                        <div class="flex flex-col gap-1.5">
                            <p class="font-mono text-xs text-foreground">
                                <code>"overlay.show(#{ ... })"</code>
                            </p>
                            <p class="hud-description">
                                "Queues an alert on /overlay/alerts (up to 8 per run). Supply duration_ms (250–60000) and at least one of text (<= 4 KiB), image, video, or sound matching a file in the media library. Optional position: #{ x, y, width, height } in integer % of canvas (x/y offset from center)."
                            </p>
                            code_block(
                                code: "overlay.show(#{\n    text: message.author + \" rolled \" + roll.to_string(),\n    image: \"jackpot.gif\",\n    sound: \"jackpot.mp3\",\n    position: #{ x: 0, y: 0, width: 50, height: 60 },\n    duration_ms: 8000\n});"
                            )
                        </div>

                        <div class="flex flex-col gap-1.5">
                            <p class="font-mono text-xs text-foreground">
                                <code>"discord.send(url, content_or_payload)"</code>
                            </p>
                            <p class="hud-description">
                                "Posts to a Discord webhook URL. Pass a string (<= 2,000 chars) or a JSON map (e.g. content, embeds). allowed_mentions defaults to { parse: [] }."
                            </p>
                            code_block(
                                code: "discord.send(secret.discord_webhook, #{\n    content: \"Stream is live!\",\n    embeds: [#{ title: \"Watch\", description: links }]\n});"
                            )
                        </div>

                        <div class="flex flex-col gap-1.5">
                            <p class="font-mono text-xs text-foreground">
                                <code>"http.post(url, body [, headers])"</code>
                            </p>
                            <p class="hud-description">
                                "POSTs JSON body (<= 64 KiB) to an http/https URL (10 s timeout). Optional headers map (<= 16 string headers; host, content-length, transfer-encoding, connection, upgrade disallowed). Up to 8 outbound requests total per run, delivered asynchronously after commit."
                            </p>
                            code_block(
                                code: "http.post(vars.hook_url, #{ event: event.type }, #{\n    \"Authorization\": \"Bearer \" + secret.api_token\n});"
                            )
                        </div>
                    </section>

                    <section class="flex flex-col gap-2 px-4 py-3.5">
                        <h3 class="hud-label text-foreground">
                            "Return value, errors & limits"
                        </h3>
                        <dl class="divide-y divide-border/60">
                            ref_item(
                                symbol: "return value",
                                description: "Return a String (<= 4 KiB) to record output in Handlers Log, or () for no output. Scripts do not send chat replies."
                            )
                            ref_item(
                                symbol: "throw \"msg\"",
                                description: "Aborts the handler, logs the error, and rolls back state, viewer, alerts, and outbound requests (chat messages stay visible)."
                            )
                            ref_item(
                                symbol: "sandbox limits",
                                description: "No filesystem, network, or module access. Max 20,000 ops, 16 call levels, 64 variables, 8 KiB strings, 256-item arrays/maps, 16 KiB script size, 64 handlers."
                            )
                        </dl>
                    </section>
                </div>
            </div>
        </aside>
    })
}
