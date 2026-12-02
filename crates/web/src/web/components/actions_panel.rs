use crate::web::components::ui::button::{ButtonVariant, button};
use rtmp_core::notifications::{NotificationDispatcher, NotificationTarget};
use rtmp_core::server::state::AppHandle;
use topcoat::{
    Result,
    context::{Cx, context},
    runtime::{Event, procedure, signal},
    view::{View, attributes, component, view},
};

pub(crate) fn start_test_stream(app: &AppHandle) -> String {
    if app.stream.status().state == rtmp_core::server::preview::StreamState::Live {
        return "Cannot run a test stream while publishing live".to_owned();
    }
    if app.stream.is_test_stream_running() {
        return "A test stream is already in progress".to_owned();
    }

    let config = app.config.get();
    let duration_secs = config.server.test_stream_duration_secs;
    let targets = config
        .targets
        .iter()
        .filter(|target| target.enabled)
        .cloned()
        .collect::<Vec<_>>();

    if targets.is_empty() {
        return "Enable at least one target before starting a test stream".to_owned();
    }

    app.stream
        .run_test_stream(duration_secs, targets)
        .err()
        .map(|error| error.to_string())
        .unwrap_or_default()
}

#[procedure]
async fn trigger_test_stream(cx: &Cx) -> Result<String> {
    let app: &AppHandle = context(cx);
    Ok(start_test_stream(app))
}

#[procedure]
async fn send_test_webhooks(cx: &Cx) -> Result<()> {
    let app: &AppHandle = context(cx);
    let config = app.config.get();
    let active_targets = config
        .targets
        .iter()
        .filter(|target| target.enabled)
        .map(NotificationTarget::from)
        .collect::<Vec<_>>();

    if active_targets.is_empty() {
        return Err(topcoat::router::error::bad_request(
            "Enable at least one target before sending test webhooks",
        )
        .into());
    }

    let dispatcher = NotificationDispatcher::new(&config.notifications, app.http_client.clone());

    tokio::spawn(async move {
        dispatcher.dispatch(&active_targets).await;
    });
    Ok(())
}

#[component]
pub async fn actions_panel(cx: &Cx) -> Result<impl View> {
    let testing = signal(cx, || false);
    let test_error = signal(cx, String::new);

    Ok(view! {
        <div
            class="flex flex-col gap-3 rounded-sm border border-border bg-panel p-3 sm:flex-row sm:items-center sm:justify-between"
        >
            <div class="flex flex-wrap items-center gap-2">
                button(
                    variant: ButtonVariant::Outline,
                    attrs: attributes! {
                        type="button"
                        :disabled=$(testing.get())
                        @click=$(async |_event: Event| {
                            testing.set(true);
                            test_error.set(trigger_test_stream().await);
                            testing.set(false);
                        })
                    },
                    "Test Stream"
                )
                button(
                    variant: ButtonVariant::Outline,
                    attrs: attributes! {
                        type="button"
                        :disabled=$(testing.get())
                        @click=$(async |_event: Event| {
                            testing.set(true);
                            send_test_webhooks().await;
                            testing.set(false);
                        })
                    },
                    "Test Webhooks"
                )
                <p
                    :hidden=$(test_error.get().is_empty())
                    class="font-mono text-[11px] text-live"
                >
                    $(test_error.get())
                </p>
            </div>
            <div class="flex flex-wrap gap-2">
                button(
                    variant: ButtonVariant::Secondary,
                    attrs: attributes! { type="reset" },
                    "Revert"
                )
                button(
                    variant: ButtonVariant::Primary,
                    attrs: attributes! {
                        type="submit"
                        id="saveBtn"
                        name="action"
                        value="save"
                        formaction="/api/config"
                    },
                    "Save Configuration"
                )
            </div>
        </div>
    })
}
