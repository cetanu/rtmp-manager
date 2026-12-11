use crate::web::components::configuration_form::settings_section;
use crate::web::components::ui::form::form_field;
use crate::web::components::ui::input::input;
use rtmp_core::server::state::AppHandle;
use topcoat::{
    Result,
    context::{Cx, context},
    view::{View, attributes, component, view},
};

#[component]
pub async fn chat_ingest_settings(cx: &Cx) -> Result<impl View> {
    let app: &AppHandle = context(cx);
    let chat = app.config.get().chat.clone();

    Ok(view! {
        settings_section(
            title: "Chat ingest",
            form_field(
                control_id: "spam_window_secs",
                label_text: "Repeated message window (seconds)",
                input(
                    attrs: attributes! {
                        id="spam_window_secs"
                        name="chat[spam_window_secs]"
                        type="number"
                        class="max-w-28"
                        min="1"
                        value=(chat.spam_window_secs.to_string())
                    }
                )
            )
        )
    })
}

#[component]
pub async fn focus_poll_settings(cx: &Cx) -> Result<impl View> {
    let app: &AppHandle = context(cx);
    let chat = app.config.get().chat.clone();

    Ok(view! {
        settings_section(
            title: "Focus & polls",
            form_field(
                control_id: "pomodoro_minutes",
                label_text: "Focus timer (minutes, 1–45)",
                input(
                    attrs: attributes! {
                        id="pomodoro_minutes"
                        name="chat[pomodoro_minutes]"
                        type="number"
                        class="max-w-28"
                        min="1"
                        max="45"
                        value=(chat.pomodoro_minutes.to_string())
                    }
                )
            )
            form_field(
                control_id: "pomodoro_message",
                label_text: "Focus overlay message",
                input(
                    attrs: attributes! {
                        id="pomodoro_message"
                        name="chat[pomodoro_message]"
                        maxlength="280"
                        placeholder="Message shown on the overlay while focusing"
                        value=(chat.pomodoro_message.clone())
                    }
                )
            )
            form_field(
                control_id: "poll_results_seconds",
                label_text: "Poll results display (seconds, 1–300)",
                input(
                    attrs: attributes! {
                        id="poll_results_seconds"
                        name="chat[poll_results_seconds]"
                        type="number"
                        class="max-w-28"
                        min="1"
                        max="300"
                        value=(chat.poll_results_seconds.to_string())
                    }
                )
            )
        )
    })
}
