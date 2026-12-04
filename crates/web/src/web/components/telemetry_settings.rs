use crate::web::components::configuration_form::settings_section;
use crate::web::components::ui::floating::{FloatingAlign, FloatingSide};
use crate::web::components::ui::form::{field_description, switch_field};
use crate::web::components::ui::popover::{popover, popover_content, popover_trigger};
use rtmp_core::server::state::AppHandle;
use topcoat::{
    Result,
    context::{Cx, context},
    view::{View, attributes, component, element_id, view},
};

#[component]
pub async fn telemetry_settings(cx: &Cx) -> Result<impl View> {
    let app: &AppHandle = context(cx);
    let config = app.config.get();
    let details_id = element_id(cx);
    Ok(view! {
        settings_section(
            title: "Telemetry",
            <div class="flex flex-col gap-4 md:col-span-2">
                <div class="flex flex-col gap-2">
                    switch_field(
                        control_id: "server_telemetry_enabled",
                        name: "server[telemetry_enabled]",
                        label_text: "Send Anonymous Usage Telemetry",
                        checked: config.server.telemetry_enabled
                    )
                </div>
                <div class="flex flex-col gap-3 border-l border-border pl-4">
                    <div class="hud-label text-muted-foreground">"Included categories"</div>
                    <div class="flex flex-col gap-1">
                        switch_field(
                            control_id: "server_telemetry_environment",
                            name: "server[telemetry_environment]",
                            label_text: "Environment",
                            checked: config.server.telemetry_environment
                        )
                        field_description(
                            "OS, CPU architecture, FFmpeg major version"
                        )
                    </div>
                    <div class="flex flex-col gap-1">
                        switch_field(
                            control_id: "server_telemetry_usage",
                            name: "server[telemetry_usage]",
                            label_text: "Feature Usage",
                            checked: config.server.telemetry_usage
                        )
                        field_description(
                            "Streams started, enabled targets, automations, media library count, and OBS overlay connections."
                        )
                    </div>
                    <div class="flex flex-col gap-1">
                        switch_field(
                            control_id: "server_telemetry_errors",
                            name: "server[telemetry_errors]",
                            label_text: "Error Categories",
                            checked: config.server.telemetry_errors
                        )
                        field_description(
                            "Aggregate failure counts for relays, HLS preview, automations, and chat sources."
                        )
                    </div>
                </div>
            </div>
        )
    })
}
