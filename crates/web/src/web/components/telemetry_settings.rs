use crate::web::components::configuration_form::settings_section;
use crate::web::components::ui::floating::{
    FLOATING_SCOPE, FloatingAlign, FloatingAnchor, FloatingSide, floating_variants,
};
use crate::web::components::ui::form::{field_description, switch_field};
use rtmp_core::server::state::AppHandle;
use topcoat::{
    Result,
    context::{Cx, context},
    view::{View, class, component, view},
};

#[component]
pub async fn telemetry_settings(cx: &Cx) -> Result<impl View> {
    let app: &AppHandle = context(cx);
    let config = app.config.get();
    Ok(view! {
        settings_section(
            title: "Telemetry",
            <div class="flex flex-col gap-3 md:col-span-2">
                switch_field(
                    control_id: "server_telemetry_enabled",
                    name: "server[telemetry_enabled]",
                    label_text: "Send Anonymous Usage Telemetry",
                    checked: config.server.telemetry_enabled
                )
                field_description(
                    "Telemetry is completely anonymous—no IP addresses, stream keys, URLs, usernames, chat text, or raw errors are ever collected. Reports are batched and sent periodically rather than instantly when actions occur, so timing information cannot be used to determine a person's identity. Can also be disabled via DO_NOT_TRACK=1 or RTMP_MANAGER_TELEMETRY=0."
                )
                <div>
                    <span class=(class!("group relative inline-flex", FLOATING_SCOPE))>
                        <span
                            tabindex="0"
                            class="cursor-help text-xs text-muted-foreground underline decoration-dotted underline-offset-4 hover:text-foreground focus-visible:text-foreground focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-ring"
                        >
                            "What is actually sent?"
                        </span>
                        <div
                            role="tooltip"
                            class=(class!(
                                floating_variants(
                                    FloatingAnchor::Scope,
                                    FloatingSide::Bottom,
                                    FloatingAlign::Start,
                                ),
                                "z-50 hidden max-h-[70vh] w-[min(32rem,calc(100vw-2rem))] overflow-y-auto rounded-sm border border-border bg-panel p-4 text-xs leading-relaxed text-foreground shadow-lg group-hover:block group-focus-within:block",
                            ))
                        >
                            <div class="flex flex-col gap-3">
                                <p class="text-muted-foreground">
                                    "Sent periodically (30s after startup, every 12 hours, and on shutdown) with IP stripping enabled and person profiles disabled:"
                                </p>
                                <div class="flex flex-col gap-1">
                                    <div class="hud-label text-foreground">"System & installation"</div>
                                    <ul class="list-disc space-y-0.5 pl-4 text-muted-foreground">
                                        <li>"Random anonymous installation UUID (distinct_id)"</li>
                                        <li>"App version, OS, CPU architecture, and process uptime (seconds)"</li>
                                    </ul>
                                </div>
                                <div class="flex flex-col gap-1">
                                    <div class="hud-label text-foreground">"Configuration snapshot (counts & booleans)"</div>
                                    <ul class="list-disc space-y-0.5 pl-4 text-muted-foreground">
                                        <li>"Total and enabled stream target counts"</li>
                                        <li>"SRT ingest enabled and chat queue mode enabled"</li>
                                        <li>"Twitch configured, YouTube polling, X webhook, and Kick webhook enabled flags"</li>
                                    </ul>
                                </div>
                                <div class="flex flex-col gap-1">
                                    <div class="hud-label text-foreground">"Automations & media library counts"</div>
                                    <ul class="list-disc space-y-0.5 pl-4 text-muted-foreground">
                                        <li>"Total, enabled, chat-triggered, and webhook-triggered automation counts"</li>
                                        <li>"Media library counts (total, image, video, and audio)"</li>
                                    </ul>
                                </div>
                                <div class="flex flex-col gap-1">
                                    <div class="hud-label text-foreground">"Periodic usage deltas (since last report)"</div>
                                    <ul class="list-disc space-y-0.5 pl-4 text-muted-foreground">
                                        <li>"Streams started and total stream duration (seconds)"</li>
                                        <li>"Error and warning log counts"</li>
                                        <li>"Webhooks received and rejected; automations executed and failed"</li>
                                        <li>"Chat messages received; focus mode and poll mode activations"</li>
                                        <li>"Media uploads (image, video, audio counts and total bytes)"</li>
                                        <li>"Redacted and encrypted config exports"</li>
                                    </ul>
                                </div>
                            </div>
                        </div>
                    </span>
                </div>
            </div>
        )
    })
}
