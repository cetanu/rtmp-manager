use futures_util::StreamExt;
use rtmp_core::config::ConfigForm;
use rtmp_core::server::state::{AppHandle, StreamState, StreamStatus};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use topcoat::asset::{Asset, AssetBundle, RouterBuilderAssetExt, asset};
use topcoat::runtime::PrefetchMode;
use topcoat::tailwind::stylesheet;
use topcoat::{
    Result,
    context::{Cx, context},
    router::{
        Router, RouterBuilderDiscoverExt,
        content::{
            Json,
            multipart::Multipart,
            sse::{Event as SseEvent, KeepAlive, Sse},
        },
        error::{bad_request, internal_server_error, not_found},
        page, parse_query_params,
        request::{Bytes, headers},
        response::{IntoResponse, Response},
        route,
    },
    view::{Child, View, component, view},
};

mod alerts;
pub mod auth;
pub mod components;
pub mod overlay_hub;
use components::{
    actions_panel::start_test_stream, app_navigation::app_navigation, chat_inbox::chat_inbox,
    chat_overlay::chat_overlay_page, config_transfer::config_transfer,
    configuration_form::configuration_form, log_viewer::log_viewer, metrics::metrics_page,
    stream_info::stream_info_panel, stream_preview::stream_preview,
};
pub use overlay_hub::{ChatOverlayHub, OverlaySseEvent, subscribe_overlay_events};

const TAILWIND_STYLESHEET: Asset = stylesheet!();
pub(crate) const FAVICON: Asset = asset!("rtmp.png");
pub(crate) const OVERLAY_EVENTS_SCRIPT: Asset = asset!("static/overlay-events.js");
pub(crate) const POMODORO_HOURGLASS_SCRIPT: Asset = asset!("static/pomodoro-hourglass.js");
pub(crate) const SHAKA_PLAYER_SCRIPT: Asset = asset!("static/shaka-player.hls.js");
pub(crate) const STREAM_PREVIEW_SCRIPT: Asset = asset!("static/stream-preview.js");
pub(crate) const METRICS_CHARTS_SCRIPT: Asset = asset!("static/metrics-charts.js");
pub(crate) const CONNECTION_STATUS_SCRIPT: Asset = asset!("static/connection-status.js");
pub(crate) const ERROR_TOAST_SCRIPT: Asset = asset!("static/error-toast.js");
const SETTINGS_PANELS_SCRIPT: Asset = asset!("static/settings-panels.js");
const CHAT_TEXT_SIZE_SCRIPT: Asset = asset!("static/chat-text-size.js");
const RHAI_EDITOR_SCRIPT: Asset = asset!("static/rhai-editor.js");
const RHAI_EDITOR_BUNDLE: Asset = asset!("static/rhai-editor.bundle.js");
const MAX_WEBHOOK_SIZE: usize = 128 * 1024;
const MAX_CONFIG_BODY_SIZE: usize = 1024 * 1024;
const MAX_CONFIG_IMPORT_BODY_SIZE: usize = 64 * 1024 * 1024;
const MAX_CHAT_TEST_BODY_SIZE: usize = 64 * 1024;
const MAX_POMODORO_BODY_SIZE: usize = 16 * 1024;
const MAX_POLL_BODY_SIZE: usize = 16 * 1024;
const PREVIEW_SEGMENT_CHUNK_SIZE: usize = 64 * 1024;

struct PreviewFileBody {
    initial_chunk: Option<Bytes>,
    file: Option<tokio::fs::File>,
    remaining: u64,
    chunk_size: usize,
    buffer: Vec<u8>,
}

impl PreviewFileBody {
    #[cfg(test)]
    fn new(mut file: tokio::fs::File, len: u64, chunk_size: usize) -> Self {
        let chunk_size = chunk_size.max(1);
        file.set_max_buf_size(chunk_size);
        let file = (len > 0).then_some(file);
        Self {
            initial_chunk: None,
            file,
            remaining: len,
            chunk_size,
            buffer: Vec::new(),
        }
    }

    fn with_initial_chunk(
        initial_chunk: Option<Bytes>,
        file: Option<tokio::fs::File>,
        len: u64,
        chunk_size: usize,
    ) -> Self {
        let chunk_size = chunk_size.max(1);
        Self {
            initial_chunk,
            file,
            remaining: len,
            chunk_size,
            buffer: Vec::new(),
        }
    }
}

async fn open_preview_segment(
    path: std::path::PathBuf,
    chunk_size: usize,
) -> std::io::Result<(u64, PreviewFileBody)> {
    let chunk_size = chunk_size.max(1);
    tokio::task::spawn_blocking(move || {
        use std::io::Read;

        let mut std_file = std::fs::File::open(&path)?;
        let metadata = std_file.metadata()?;
        if !metadata.is_file() {
            return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        }
        let len = metadata.len();
        if len == 0 {
            return Ok((
                0,
                PreviewFileBody::with_initial_chunk(None, None, 0, chunk_size),
            ));
        }
        let to_read = usize::try_from(len).unwrap_or(chunk_size).min(chunk_size);
        let mut first = vec![0u8; to_read];
        let n = std_file.read(&mut first)?;
        first.truncate(n);
        if n == 0 {
            return Ok((
                0,
                PreviewFileBody::with_initial_chunk(None, None, 0, chunk_size),
            ));
        }
        let file = ((n as u64) < len).then(|| {
            let mut file = tokio::fs::File::from_std(std_file);
            file.set_max_buf_size(chunk_size);
            file
        });
        Ok((
            len,
            PreviewFileBody::with_initial_chunk(Some(Bytes::from(first)), file, len, chunk_size),
        ))
    })
    .await
    .map_err(std::io::Error::other)?
}

impl http_body::Body for PreviewFileBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<std::result::Result<http_body::Frame<Self::Data>, Self::Error>>>
    {
        use tokio::io::{AsyncRead, ReadBuf};

        let this = self.get_mut();
        if let Some(chunk) = this.initial_chunk.take() {
            this.remaining = this.remaining.saturating_sub(chunk.len() as u64);
            if this.remaining == 0 {
                this.file = None;
            }
            return std::task::Poll::Ready(Some(Ok(http_body::Frame::data(chunk))));
        }
        if this.remaining == 0 {
            this.file = None;
            this.buffer = Vec::new();
            return std::task::Poll::Ready(None);
        }
        let Some(file) = this.file.as_mut() else {
            return std::task::Poll::Ready(None);
        };

        let to_read = usize::try_from(this.remaining)
            .unwrap_or(this.chunk_size)
            .min(this.chunk_size);
        if this.buffer.len() != to_read {
            this.buffer.resize(to_read, 0);
        }

        let mut read_buf = ReadBuf::new(&mut this.buffer[..to_read]);
        match std::pin::Pin::new(file).poll_read(cx, &mut read_buf) {
            std::task::Poll::Pending => std::task::Poll::Pending,
            std::task::Poll::Ready(Ok(())) => {
                let n = read_buf.filled().len();
                if n == 0 {
                    this.file = None;
                    this.remaining = 0;
                    this.buffer = Vec::new();
                    return std::task::Poll::Ready(None);
                }
                let mut chunk = std::mem::take(&mut this.buffer);
                chunk.truncate(n);
                this.remaining = this.remaining.saturating_sub(n as u64);
                if this.remaining == 0 {
                    this.file = None;
                }
                std::task::Poll::Ready(Some(Ok(http_body::Frame::data(Bytes::from(chunk)))))
            }
            std::task::Poll::Ready(Err(error)) => {
                this.file = None;
                this.remaining = 0;
                this.buffer = Vec::new();
                std::task::Poll::Ready(Some(Err(error)))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.initial_chunk.is_none() && (self.file.is_none() || self.remaining == 0)
    }

    fn size_hint(&self) -> http_body::SizeHint {
        http_body::SizeHint::with_exact(self.remaining)
    }
}

pub async fn run_web_server(
    app_handle: AppHandle,
    addr: std::net::SocketAddr,
) -> anyhow::Result<()> {
    let sampler_metrics = Arc::clone(&app_handle.metrics);
    let mut stream_status = app_handle.stream.subscribe_status();
    let app = Router::builder()
        .discover()
        .with(
            topcoat::metadata::Metadata::new()
                .description("Configuration dashboard for the RTMP Stream Multiplexer.")
                .theme_color("#0b0e14"),
        )
        .assets(AssetBundle::load()?)
        .with(app_handle)
        .layer(topcoat::runtime::RuntimeLayer::new())
        .with(PrefetchMode::Never)
        .build();

    tokio::spawn(async move {
        let mut sample_timer = Box::pin(tokio::time::sleep(metrics_sample_interval(
            *stream_status.borrow(),
        )));
        loop {
            tokio::select! {
                _ = &mut sample_timer => {
                    sampler_metrics.record_sample();
                    sample_timer.as_mut().reset(
                        tokio::time::Instant::now()
                            + metrics_sample_interval(*stream_status.borrow()),
                    );
                }
                changed = stream_status.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    sample_timer.as_mut().reset(
                        tokio::time::Instant::now()
                            + metrics_sample_interval(*stream_status.borrow()),
                    );
                }
            }
        }
    });

    let listener = TcpListener::bind(addr).await?;
    tracing::info!(
        "Web interface listening on http://{}",
        listener.local_addr()?
    );
    topcoat::serve(listener, app).await?;
    Ok(())
}

fn metrics_sample_interval(status: StreamStatus) -> Duration {
    if status.state == StreamState::Offline {
        Duration::from_secs(5)
    } else {
        Duration::from_secs(1)
    }
}

#[component]
async fn app_styles(cx: &Cx) -> Result<impl View> {
    Ok(view! {
        <link rel="preconnect" href="https://fonts.googleapis.com" />
        <link
            rel="preconnect"
            href="https://fonts.gstatic.com"
            crossorigin="crossorigin"
        />
        <link
            href="https://fonts.googleapis.com/css2?family=Inter:wght@400;600;700&family=JetBrains+Mono:wght@400;500;600;700&display=swap"
            rel="stylesheet"
        />
        <link rel="stylesheet" href=(TAILWIND_STYLESHEET) />
    })
}

#[component]
async fn app_page(cx: &Cx, active_page: &'static str, child: Child<'_>) -> Result<impl View> {
    Ok(view! {
        <!DOCTYPE html>
        <html lang="en" class="dark">
            <head>
                <meta charset="UTF-8" />
                <meta name="viewport" content="width=device-width, initial-scale=1.0" />
                topcoat::metadata::tags()
                <link rel="icon" type="image/png" href=(FAVICON) />
                app_styles()
                topcoat::dev::script()
                topcoat::runtime::script()
                <script src=(SHAKA_PLAYER_SCRIPT) defer="defer"></script>
                <script src=(STREAM_PREVIEW_SCRIPT) defer="defer"></script>
                <script src=(METRICS_CHARTS_SCRIPT) defer="defer"></script>
                <script src=(CONNECTION_STATUS_SCRIPT) defer="defer"></script>
                <script src=(ERROR_TOAST_SCRIPT) defer="defer"></script>
                <script src=(SETTINGS_PANELS_SCRIPT) defer="defer"></script>
                <script src=(CHAT_TEXT_SIZE_SCRIPT) defer="defer"></script>
                <script src=(RHAI_EDITOR_SCRIPT) defer="defer"></script>
                <script src=(POMODORO_HOURGLASS_SCRIPT) defer="defer"></script>
                <script src=(alerts::SCRIPT) defer="defer"></script>
            </head>
            <body data-page=(active_page) class="min-h-screen selection:bg-signal/30">
                <error-toaster
                    class="fixed top-4 right-4 z-50 flex max-w-sm w-full flex-col gap-2 pointer-events-none px-3"
                    style="position: fixed !important; top: 1rem !important; right: 1rem !important; z-index: 9999 !important; display: flex !important; flex-direction: column !important; gap: 0.5rem !important; pointer-events: none !important; max-width: 24rem !important; width: calc(100% - 2rem) !important;"
                ></error-toaster>
                app_navigation(active_page: active_page)
                <main class="mx-auto w-full max-w-[1600px] px-4 py-4 sm:px-5">
                    (child)
                </main>
            </body>
        </html>
    })
}

#[page("/", with(topcoat::metadata::Metadata::new().title("Preview · RTMP Manager")))]
async fn home(cx: &Cx) -> Result<impl View> {
    Ok(view! { app_page(active_page: "preview", stream_preview()) })
}

#[page(
    "/overview",
    with(topcoat::metadata::Metadata::new().title("Preview · RTMP Manager"))
)]
async fn overview_page(cx: &Cx) -> Result<impl View> {
    Ok(view! { app_page(active_page: "preview", stream_preview()) })
}

#[page(
    "/preview",
    with(topcoat::metadata::Metadata::new().title("Preview · RTMP Manager"))
)]
async fn preview_page(cx: &Cx) -> Result<impl View> {
    Ok(view! { app_page(active_page: "preview", stream_preview()) })
}

#[page(
    "/metrics",
    with(topcoat::metadata::Metadata::new().title("Metrics · RTMP Manager"))
)]
async fn metrics_page_route(cx: &Cx) -> Result<impl View> {
    Ok(view! { app_page(active_page: "metrics", metrics_page()) })
}

#[component]
async fn comms_content(cx: &Cx) -> Result<impl View> {
    Ok(view! { chat_inbox() })
}

#[page("/comms", with(topcoat::metadata::Metadata::new().title("Comms · RTMP Manager")))]
async fn comms_page(cx: &Cx) -> Result<impl View> {
    Ok(view! { app_page(active_page: "comms", comms_content()) })
}

#[page("/chat", with(topcoat::metadata::Metadata::new().title("Comms · RTMP Manager")))]
async fn chat_page(cx: &Cx) -> Result<impl View> {
    Ok(view! { app_page(active_page: "comms", comms_content()) })
}

#[component]
async fn events_content(cx: &Cx) -> Result<impl View> {
    Ok(view! {
        <div class="group/events grid grid-cols-1 items-start gap-4 lg:grid-cols-2">
            <div class="min-w-0">
                crate::web::components::chat_automations::chat_automations()
                crate::web::components::automation_media::media_dialog()
            </div>
            <div
                class="min-w-0 lg:sticky lg:top-4 lg:max-h-[calc(100dvh-2rem)] lg:overflow-y-auto"
            >
                crate::web::components::scripting_reference::scripting_reference()
            </div>
        </div>
    })
}

#[page(
    "/events",
    with(topcoat::metadata::Metadata::new().title("Events · RTMP Manager"))
)]
async fn events_page(cx: &Cx) -> Result<impl View> {
    Ok(view! { app_page(active_page: "events", events_content()) })
}

#[page("/overlay/chat")]
async fn chat_overlay_route(cx: &Cx) -> Result<impl View> {
    Ok(view! { chat_overlay_page() })
}

#[page("/logs", with(topcoat::metadata::Metadata::new().title("Logs · RTMP Manager")))]
async fn logs_page(cx: &Cx) -> Result<impl View> {
    Ok(view! { app_page(active_page: "logs", log_viewer()) })
}

#[page(
    "/settings",
    with(topcoat::metadata::Metadata::new().title("Settings · RTMP Manager"))
)]
async fn settings_page(cx: &Cx) -> Result<impl View> {
    Ok(view! {
        app_page(active_page: "settings", configuration_form(active_page: "settings"))
    })
}

#[page(
    "/targets",
    with(topcoat::metadata::Metadata::new().title("Targets · RTMP Manager"))
)]
async fn targets_page(cx: &Cx) -> Result<impl View> {
    Ok(view! {
        app_page(
            active_page: "targets",
            stream_info_panel()
            configuration_form(active_page: "targets")
        )
    })
}

#[page(
    "/export",
    with(topcoat::metadata::Metadata::new().title("Export · RTMP Manager"))
)]
async fn export_page(cx: &Cx) -> Result<impl View> {
    Ok(view! { app_page(active_page: "export", config_transfer()) })
}

topcoat::router::path_param!(preview_file);

#[route(GET "/api/preview/{preview_file}")]
async fn get_preview_file(cx: &Cx) -> Result<Response> {
    let app: &AppHandle = context(cx);
    let name = preview_file(cx);
    let Some(path) = app.stream.preview_file(name) else {
        return Err(not_found().into());
    };
    let is_playlist = name.ends_with(".m3u8");
    let (content_type, body, content_length) = if is_playlist {
        let bytes = match tokio::fs::read(&path).await {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(not_found().into());
            }
            Err(error) => return Err(internal_server_error(error).into()),
        };
        let len = bytes.len() as u64;
        (
            "application/vnd.apple.mpegurl",
            topcoat::router::Body::from(bytes),
            len,
        )
    } else {
        let (len, stream_body) = match open_preview_segment(path, PREVIEW_SEGMENT_CHUNK_SIZE).await
        {
            Ok(result) => result,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(not_found().into());
            }
            Err(error) => return Err(internal_server_error(error).into()),
        };
        ("video/mp2t", topcoat::router::Body::new(stream_body), len)
    };
    let mut response = Response::new(body);
    response.headers_mut().insert(
        topcoat::router::header::CONTENT_TYPE,
        topcoat::router::HeaderValue::from_static(content_type),
    );
    response.headers_mut().insert(
        topcoat::router::header::CONTENT_LENGTH,
        topcoat::router::HeaderValue::from(content_length),
    );
    response.headers_mut().insert(
        topcoat::router::header::CACHE_CONTROL,
        topcoat::router::HeaderValue::from_static("no-store"),
    );
    Ok(response)
}

#[route(GET "/api/stream/status")]
async fn get_stream_status(cx: &Cx) -> Result<Json<StreamStatus>> {
    let app: &AppHandle = context(cx);
    Ok(Json(app.stream.status()))
}

#[derive(Debug, Deserialize)]
struct AcknowledgeChatMessage {
    id: u64,
}

#[route(POST "/api/config", with(topcoat::router::BodyLimit::max(MAX_CONFIG_BODY_SIZE)))]
async fn update_config(cx: &Cx, body: Bytes) -> Result<Response> {
    let app: &AppHandle = context(cx);

    let form: ConfigForm = match serde_qs::Config::new()
        .use_form_encoding(true)
        .deserialize_bytes(&body)
    {
        Ok(f) => f,
        Err(e) => {
            tracing::error!("Failed to parse form: {}", e);
            return Err(bad_request("Invalid form data").into());
        }
    };

    if form.is_empty() {
        tracing::error!("Config form contained no recognized configuration fields");
        return Err(
            bad_request("No configuration fields were recognized; nothing was saved").into(),
        );
    }

    let return_to = match form.return_to.as_deref() {
        Some("/targets") => "/targets",
        _ => "/settings",
    };

    let redirect = (
        topcoat::router::StatusCode::SEE_OTHER,
        [(topcoat::router::header::LOCATION, return_to)],
    );

    let previous_target_ids: Vec<String> = app
        .config
        .get()
        .targets
        .iter()
        .map(|target| target.id.clone())
        .collect();

    let (new_config, _changed, chat_changed) = match app.config.save_form(form).await {
        Ok(res) => res,
        Err(error) => return Err(bad_request(error.to_string()).into()),
    };

    for old_id in previous_target_ids {
        if !new_config.targets.iter().any(|target| target.id == old_id)
            && let Err(error) = app.disconnect_target_oauth(&old_id).await
        {
            tracing::warn!(target_id = %old_id, "Failed to clean up OAuth token for removed target: {error:#}");
        }
    }

    if chat_changed && let Err(error) = app.apply_chat_config().await {
        tracing::error!("Failed to apply chat configuration: {error:#}");
        return Err(internal_server_error(topcoat::Error::from_anyhow(error)).into());
    }

    let is_fetch = headers(cx)
        .get("x-requested-with")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("fetch"));
    if is_fetch {
        return topcoat::router::StatusCode::NO_CONTENT.into_response(cx);
    }

    redirect.into_response(cx)
}

#[route(
    POST "/api/test-stream",
    with(topcoat::router::BodyLimit::max(MAX_POLL_BODY_SIZE))
)]
async fn run_test_stream(cx: &Cx) -> Result<Response> {
    let app: &AppHandle = context(cx);
    let error = start_test_stream(app);
    if !error.is_empty() {
        return Err(bad_request(error).into());
    }

    topcoat::router::StatusCode::NO_CONTENT.into_response(cx)
}

#[route(GET "/api/config", with(topcoat::router::BodyLimit::max(MAX_CONFIG_BODY_SIZE)))]
async fn get_config(cx: &Cx) -> Result<Response> {
    let app: &AppHandle = context(cx);
    let exported = app
        .config
        .export()
        .await
        .map_err(topcoat::Error::from_anyhow)
        .map_err(internal_server_error)?;
    (
        [(topcoat::router::header::CACHE_CONTROL, "no-store, private")],
        Json(exported),
    )
        .into_response(cx)
}

#[derive(Deserialize)]
struct SecretExportForm {
    passphrase: String,
}

#[route(POST "/api/config/export-secrets", with(topcoat::router::BodyLimit::max(8192)))]
async fn export_config_secrets(cx: &Cx, body: Bytes) -> Result<Response> {
    static EXPORT_SLOT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let Ok(permit) = EXPORT_SLOT.try_acquire() else {
        return (
            topcoat::router::StatusCode::TOO_MANY_REQUESTS,
            "An export is already in progress",
        )
            .into_response(cx);
    };
    let app: &AppHandle = context(cx);
    let config = app.config.get();
    if config.web_auth.username.is_empty() || config.web_auth.password.is_empty() {
        return (
            topcoat::router::StatusCode::FORBIDDEN,
            "Configure dashboard authentication before exporting secrets",
        )
            .into_response(cx);
    }
    // Require a browser origin for this sensitive download, in addition to the auth middleware.
    let request_headers = headers(cx);
    let origin = request_headers.get("origin").and_then(|v| v.to_str().ok());
    let host = request_headers.get("host").and_then(|v| v.to_str().ok());
    if !origin.zip(host).is_some_and(|(origin, host)| {
        origin
            .strip_prefix("https://")
            .or_else(|| origin.strip_prefix("http://"))
            == Some(host)
    }) {
        return (
            topcoat::router::StatusCode::FORBIDDEN,
            "Same-origin request required",
        )
            .into_response(cx);
    }
    let form: SecretExportForm = serde_qs::Config::new()
        .use_form_encoding(true)
        .deserialize_bytes(&body)
        .map_err(|_| bad_request("Invalid export form"))?;
    let bundle = app
        .config
        .export_with_secrets()
        .await
        .map_err(topcoat::Error::from_anyhow)
        .map_err(internal_server_error)?;
    let encrypted = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        rtmp_core::backup::encrypted_export(&bundle, form.passphrase)
    })
    .await
    .map_err(|_| bad_request("Backup export failed"))?
    .map_err(|_| bad_request("Unable to export: check your backup passphrase"))?;
    (
        [
            (topcoat::router::header::CACHE_CONTROL, "no-store, private"),
            (
                topcoat::router::header::CONTENT_TYPE,
                "application/octet-stream",
            ),
            (
                topcoat::router::header::CONTENT_DISPOSITION,
                "attachment; filename=rtmp-config.json.age",
            ),
        ],
        encrypted,
    )
        .into_response(cx)
}

#[route(
    POST "/api/config/import",
    with(topcoat::router::BodyLimit::max(MAX_CONFIG_IMPORT_BODY_SIZE))
)]
async fn import_config(cx: &Cx, body: Bytes) -> Result<Response> {
    let app: &AppHandle = context(cx);
    let outcome = match app.config.import(&body).await {
        Ok(res) => res,
        Err(error) => return Err(bad_request(error.to_string()).into()),
    };

    if outcome.chat_changed
        && let Err(error) = app.apply_chat_config().await
    {
        return Err(internal_server_error(topcoat::Error::from_anyhow(error)).into());
    }
    if outcome.automations_changed
        && let Err(error) = app.chat.notify_changed().await
    {
        return Err(internal_server_error(topcoat::Error::from_anyhow(error)).into());
    }

    topcoat::router::StatusCode::NO_CONTENT.into_response(cx)
}

#[route(
    POST "/api/config/import-file",
    with(topcoat::router::BodyLimit::max(MAX_CONFIG_IMPORT_BODY_SIZE))
)]
async fn import_config_file(cx: &Cx, mut multipart: Multipart) -> Result<Response> {
    let mut config_bytes = None;
    while let Some(field) = multipart.next_field().await? {
        if field.name() == Some("config_file") {
            let bytes = field.bytes().await?;
            config_bytes = Some(bytes);
            break;
        }
    }
    let config_bytes =
        config_bytes.ok_or_else(|| bad_request("The form did not contain a config_file upload"))?;

    let app: &AppHandle = context(cx);
    let outcome = match app.config.import(&config_bytes).await {
        Ok(res) => res,
        Err(error) => return Err(bad_request(error.to_string()).into()),
    };

    if outcome.chat_changed
        && let Err(error) = app.apply_chat_config().await
    {
        return Err(internal_server_error(topcoat::Error::from_anyhow(error)).into());
    }
    if outcome.automations_changed
        && let Err(error) = app.chat.notify_changed().await
    {
        return Err(internal_server_error(topcoat::Error::from_anyhow(error)).into());
    }

    redirect_to(cx, "/export")
}

fn redirect_to(cx: &Cx, location: &'static str) -> Result<Response> {
    (
        topcoat::router::StatusCode::SEE_OTHER,
        [(topcoat::router::header::LOCATION, location)],
    )
        .into_response(cx)
}

#[route(GET "/api/chat")]
async fn get_chat_inbox(cx: &Cx) -> Result<Response> {
    let app: &AppHandle = context(cx);
    let snapshot = app
        .chat
        .snapshot()
        .await
        .map_err(topcoat::Error::from_anyhow)?;
    (
        [(topcoat::router::header::CACHE_CONTROL, "no-store")],
        Json(snapshot),
    )
        .into_response(cx)
}

#[route(
    POST "/api/chat/acknowledge",
    with(topcoat::router::BodyLimit::max(MAX_POLL_BODY_SIZE))
)]
async fn acknowledge_chat_message(
    cx: &Cx,
    Json(request): Json<AcknowledgeChatMessage>,
) -> Result<Response> {
    let app: &AppHandle = context(cx);
    app.chat
        .acknowledge(request.id)
        .await
        .map_err(topcoat::Error::from_anyhow)?;

    topcoat::router::StatusCode::NO_CONTENT.into_response(cx)
}

#[route(
    POST "/api/chat/test",
    with(topcoat::router::BodyLimit::max(MAX_CHAT_TEST_BODY_SIZE))
)]
async fn send_test_chat_message(cx: &Cx, body: Bytes) -> Result<Response> {
    let app: &AppHandle = context(cx);
    let request = if body.is_empty() {
        None
    } else {
        match serde_json::from_slice::<rtmp_core::chat::TestChatMessageRequest>(&body) {
            Ok(req) => Some(req),
            Err(error) => return Err(bad_request(format!("Invalid JSON payload: {error}")).into()),
        }
    };
    app.chat
        .enqueue_test(request)
        .await
        .map_err(topcoat::Error::from_anyhow)
        .map_err(internal_server_error)?;
    Json(
        app.chat
            .snapshot()
            .await
            .map_err(topcoat::Error::from_anyhow)?,
    )
    .into_response(cx)
}

#[derive(Debug, Deserialize)]
struct StartPomodoroRequest {
    #[serde(default)]
    duration_minutes: Option<u64>,
    #[serde(default)]
    duration_secs: Option<u64>,
    #[serde(default)]
    message: Option<String>,
}

#[route(
    POST "/api/chat/pomodoro",
    with(topcoat::router::BodyLimit::max(MAX_POMODORO_BODY_SIZE))
)]
async fn start_chat_pomodoro(cx: &Cx, body: Bytes) -> Result<Response> {
    let app: &AppHandle = context(cx);
    let request: StartPomodoroRequest = if body.is_empty() {
        StartPomodoroRequest {
            duration_minutes: None,
            duration_secs: None,
            message: None,
        }
    } else {
        match serde_json::from_slice(&body) {
            Ok(req) => req,
            Err(error) => return Err(bad_request(format!("Invalid JSON payload: {error}")).into()),
        }
    };
    let duration_secs = request.duration_secs.unwrap_or_else(|| {
        request
            .duration_minutes
            .unwrap_or(rtmp_core::chat::POMODORO_MIN_DURATION_SECS / 60)
            .saturating_mul(60)
    });
    let message = request.message.unwrap_or_default();
    let snapshot = app
        .chat
        .start_pomodoro(message, duration_secs)
        .await
        .map_err(|error| bad_request(error.to_string()))?;
    Json(snapshot).into_response(cx)
}

#[route(
    DELETE "/api/chat/pomodoro",
    with(topcoat::router::BodyLimit::max(MAX_POMODORO_BODY_SIZE))
)]
async fn stop_chat_pomodoro(cx: &Cx) -> Result<Response> {
    let app: &AppHandle = context(cx);
    Json(
        app.chat
            .stop_pomodoro()
            .await
            .map_err(topcoat::Error::from_anyhow)?,
    )
    .into_response(cx)
}

#[derive(Debug, Deserialize)]
struct StartPollRequest {
    question: String,
    options: Vec<String>,
    #[serde(default)]
    results_seconds: Option<u64>,
}

#[route(POST "/api/chat/poll", with(topcoat::router::BodyLimit::max(MAX_POLL_BODY_SIZE)))]
async fn start_chat_poll(cx: &Cx, Json(request): Json<StartPollRequest>) -> Result<Response> {
    let app: &AppHandle = context(cx);
    let results_seconds = request
        .results_seconds
        .unwrap_or(app.config.get().chat.poll_results_seconds);
    let snapshot = app
        .chat
        .start_poll(request.question, request.options, results_seconds)
        .await
        .map_err(|error| bad_request(error.to_string()))?;
    Json(snapshot).into_response(cx)
}

#[route(
    DELETE "/api/chat/poll",
    with(topcoat::router::BodyLimit::max(MAX_POLL_BODY_SIZE))
)]
async fn stop_chat_poll(cx: &Cx) -> Result<Response> {
    let app: &AppHandle = context(cx);
    Json(
        app.chat
            .stop_poll()
            .await
            .map_err(topcoat::Error::from_anyhow)?,
    )
    .into_response(cx)
}

#[route(
    DELETE "/api/chat/poll/clear",
    with(topcoat::router::BodyLimit::max(MAX_POLL_BODY_SIZE))
)]
async fn clear_chat_poll(cx: &Cx) -> Result<Response> {
    let app: &AppHandle = context(cx);
    Json(
        app.chat
            .clear_poll()
            .await
            .map_err(topcoat::Error::from_anyhow)?,
    )
    .into_response(cx)
}

#[route(GET "/api/metrics/events")]
async fn metrics_events(
    cx: &Cx,
) -> Result<Sse<impl futures_util::Stream<Item = Result<SseEvent>> + use<>>> {
    let app: &AppHandle = context(cx);
    let samples = app.metrics.subscribe();
    let initial = futures_util::stream::once(std::future::ready(
        SseEvent::new()
            .event("metrics_history")
            .json_data(&app.metrics.history()),
    ));
    let changes = futures_util::stream::unfold(samples, |mut samples| async move {
        samples.changed().await.ok()?;
        let event = samples
            .borrow_and_update()
            .as_ref()
            .map(|sample| SseEvent::new().event("metrics_sample").json_data(sample))
            .unwrap_or_else(|| Ok(SseEvent::new().event("metrics_sample").data("null")));
        Some((event, samples))
    });
    Ok(Sse::new(initial.chain(changes)).keep_alive(KeepAlive::new()))
}

#[derive(Debug, Deserialize, Default)]
struct OverlayEventsQuery {
    #[serde(default)]
    since: Option<u64>,
}

fn parse_overlay_since_revision(cx: &Cx) -> Option<u64> {
    let last_event_id = headers(cx)
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok());
    if last_event_id.is_some() {
        return last_event_id;
    }
    parse_query_params::<OverlayEventsQuery>(cx)
        .ok()
        .and_then(|query| query.since)
}

#[route(GET "/api/overlay/events")]
async fn overlay_events(
    cx: &Cx,
) -> Result<Sse<impl futures_util::Stream<Item = Result<SseEvent>> + use<>>> {
    let app: &AppHandle = context(cx);
    app.telemetry.record_chat_overlay_connected();
    let since_revision = parse_overlay_since_revision(cx);
    let changes = subscribe_overlay_events(app.chat.clone(), since_revision).map(|event| {
        let mut sse = SseEvent::new().event(event.event).data(event.data.as_ref());
        if let Some(id) = event.id {
            sse = sse.id(id.to_string());
        }
        Ok(sse)
    });

    Ok(Sse::new(changes).keep_alive(KeepAlive::new()))
}

#[route(POST "/api/webhook", with(topcoat::router::BodyLimit::max(MAX_WEBHOOK_SIZE)))]
async fn receive_webhook(cx: &Cx, body: Bytes) -> Result<Response> {
    let app: &AppHandle = context(cx);
    app.metrics.add_webhooks_received(1);
    let header_list = collect_request_headers(cx);
    let content_type = header_list
        .iter()
        .find(|(name, _)| name == "content-type")
        .map(|(_, value)| value.as_str());
    let body_bytes = body.len();

    if body_bytes > MAX_WEBHOOK_SIZE {
        app.metrics.add_webhooks_rejected(1);
        let detail = "Webhook body exceeds 128 KiB";
        tracing::warn!(
            method = "POST",
            platform = "unknown",
            status = 400,
            content_type = content_type.unwrap_or(""),
            body_bytes,
            reason = detail,
            "Webhook rejected"
        );
        app.webhook_audit
            .record(rtmp_core::webhook_audit::WebhookAuditRecord {
                method: "POST",
                platform: "unknown",
                outcome: rtmp_core::webhook_audit::WebhookOutcome::Rejected,
                status_code: 400,
                detail: Some(detail),
                content_type,
                headers: &header_list,
                body: &body,
            });
        return Err(bad_request(detail).into());
    }

    let event = rtmp_core::chat::util::WebhookEvent {
        headers: header_list.iter().cloned().collect(),
        body: body.to_vec(),
    };
    let platform = Platform::from_event(&event);
    let settings = app.config.get().effective_chat_settings();
    let Some(platform) = platform else {
        app.metrics.add_webhooks_rejected(1);
        let detail = "Webhook signature is missing";
        tracing::warn!(
            method = "POST",
            platform = "unknown",
            status = 400,
            content_type = content_type.unwrap_or(""),
            body_bytes,
            reason = detail,
            "Rejected webhook without a recognized platform signature"
        );
        app.webhook_audit
            .record(rtmp_core::webhook_audit::WebhookAuditRecord {
                method: "POST",
                platform: "unknown",
                outcome: rtmp_core::webhook_audit::WebhookOutcome::Rejected,
                status_code: 400,
                detail: Some(detail),
                content_type,
                headers: &header_list,
                body: &event.body,
            });
        return Err(bad_request(detail).into());
    };
    let message = match platform {
        Platform::Kick => {
            match rtmp_core::chat::kick::process_event(&app.http_client, &settings, &event).await {
                Ok(message) => message,
                Err(error) => {
                    let reason = format!("{error:#}");
                    app.metrics.add_webhooks_rejected(1);
                    tracing::warn!(
                        method = "POST",
                        platform = platform.as_str(),
                        status = 400,
                        content_type = content_type.unwrap_or(""),
                        body_bytes,
                        reason = %reason,
                        "Rejected Kick webhook"
                    );
                    app.webhook_audit
                        .record(rtmp_core::webhook_audit::WebhookAuditRecord {
                            method: "POST",
                            platform: platform.as_str(),
                            outcome: rtmp_core::webhook_audit::WebhookOutcome::Rejected,
                            status_code: 400,
                            detail: Some(&reason),
                            content_type,
                            headers: &header_list,
                            body: &event.body,
                        });
                    return Err(bad_request("Rejected Kick webhook").into());
                }
            }
        }
        Platform::X => match rtmp_core::chat::x::process_event(&settings, &event) {
            Ok(message) => message,
            Err(error) => {
                let reason = format!("{error:#}");
                app.metrics.add_webhooks_rejected(1);
                tracing::warn!(
                    method = "POST",
                    platform = platform.as_str(),
                    status = 400,
                    content_type = content_type.unwrap_or(""),
                    body_bytes,
                    reason = %reason,
                    "Rejected X webhook"
                );
                app.webhook_audit
                    .record(rtmp_core::webhook_audit::WebhookAuditRecord {
                        method: "POST",
                        platform: platform.as_str(),
                        outcome: rtmp_core::webhook_audit::WebhookOutcome::Rejected,
                        status_code: 400,
                        detail: Some(&reason),
                        content_type,
                        headers: &header_list,
                        body: &event.body,
                    });
                return Err(bad_request("Rejected X webhook").into());
            }
        },
    };
    let detail = if let Some(message) = message {
        match app.chat.enqueue(message).await {
            Ok(rtmp_core::chat::EnqueueOutcome::Accepted) => "Chat message queued",
            Ok(rtmp_core::chat::EnqueueOutcome::Dropped) => "Chat message dropped (inbox full)",
            Ok(rtmp_core::chat::EnqueueOutcome::Duplicate) => {
                let detail = "Duplicate event";
                tracing::info!(
                    method = "POST",
                    platform = platform.as_str(),
                    status = 200,
                    content_type = content_type.unwrap_or(""),
                    body_bytes,
                    reason = detail,
                    "Ignored duplicate webhook event"
                );
                app.webhook_audit
                    .record(rtmp_core::webhook_audit::WebhookAuditRecord {
                        method: "POST",
                        platform: platform.as_str(),
                        outcome: rtmp_core::webhook_audit::WebhookOutcome::Duplicate,
                        status_code: 200,
                        detail: Some(detail),
                        content_type,
                        headers: &header_list,
                        body: &event.body,
                    });
                return topcoat::router::StatusCode::OK.into_response(cx);
            }
            Err(error) => {
                let reason = format!("Failed to enqueue chat message: {error:#}");
                tracing::error!(
                    method = "POST",
                    platform = platform.as_str(),
                    status = 500,
                    content_type = content_type.unwrap_or(""),
                    body_bytes,
                    reason = %reason,
                    "Webhook processing failed"
                );
                app.webhook_audit
                    .record(rtmp_core::webhook_audit::WebhookAuditRecord {
                        method: "POST",
                        platform: platform.as_str(),
                        outcome: rtmp_core::webhook_audit::WebhookOutcome::Error,
                        status_code: 500,
                        detail: Some(&reason),
                        content_type,
                        headers: &header_list,
                        body: &event.body,
                    });
                return Err(internal_server_error(topcoat::Error::from_anyhow(error)).into());
            }
        }
    } else {
        "Non-chat event"
    };

    let webhook =
        rtmp_core::chat::automations::IncomingWebhook::from_event(platform.as_str(), &event);
    if let Err(error) = app.chat.process_webhook(webhook).await {
        let reason = format!("Automation processing failed: {error:#}");
        tracing::error!(
            method = "POST",
            platform = platform.as_str(),
            status = 500,
            content_type = content_type.unwrap_or(""),
            body_bytes,
            reason = %reason,
            "Webhook automation failed"
        );
        app.webhook_audit
            .record(rtmp_core::webhook_audit::WebhookAuditRecord {
                method: "POST",
                platform: platform.as_str(),
                outcome: rtmp_core::webhook_audit::WebhookOutcome::Error,
                status_code: 500,
                detail: Some(&reason),
                content_type,
                headers: &header_list,
                body: &event.body,
            });
        return Err(internal_server_error(topcoat::Error::from_anyhow(error)).into());
    }

    app.webhook_audit
        .record(rtmp_core::webhook_audit::WebhookAuditRecord {
            method: "POST",
            platform: platform.as_str(),
            outcome: rtmp_core::webhook_audit::WebhookOutcome::Accepted,
            status_code: 200,
            detail: Some(detail),
            content_type,
            headers: &header_list,
            body: &event.body,
        });
    tracing::info!(
        method = "POST",
        platform = platform.as_str(),
        status = 200,
        content_type = content_type.unwrap_or(""),
        body_bytes,
        detail,
        "Webhook accepted"
    );
    topcoat::router::StatusCode::OK.into_response(cx)
}

pub(crate) fn collect_request_headers(cx: &Cx) -> Vec<(String, String)> {
    headers(cx)
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|value| (name.as_str().to_ascii_lowercase(), value.to_owned()))
        })
        .collect()
}

#[derive(Clone, Copy)]
enum Platform {
    Kick,
    X,
}

impl Platform {
    fn from_event(event: &rtmp_core::chat::util::WebhookEvent) -> Option<Self> {
        if event.header("kick-event-signature").is_some() {
            Some(Self::Kick)
        } else if event.header("x-twitter-webhooks-signature").is_some() {
            Some(Self::X)
        } else {
            None
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Kick => "kick",
            Self::X => "x",
        }
    }
}

#[derive(Deserialize)]
struct WebhookCrcQuery {
    crc_token: String,
}

#[derive(Serialize)]
struct WebhookCrcResponse {
    response_token: String,
}

#[route(GET "/api/webhook", with(topcoat::router::BodyLimit::max(MAX_WEBHOOK_SIZE)))]
async fn verify_webhook_crc(cx: &Cx) -> Result<Response> {
    let app: &AppHandle = context(cx);
    let header_list = collect_request_headers(cx);
    let content_type = header_list
        .iter()
        .find(|(name, _)| name == "content-type")
        .map(|(_, value)| value.as_str());

    let query: WebhookCrcQuery = match parse_query_params::<WebhookCrcQuery>(cx) {
        Ok(query) if !query.crc_token.is_empty() => query,
        _ => {
            let detail = "Missing crc_token";
            tracing::warn!(
                method = "GET",
                platform = "x",
                status = 400,
                reason = detail,
                "Webhook CRC request rejected"
            );
            app.webhook_audit
                .record(rtmp_core::webhook_audit::WebhookAuditRecord {
                    method: "GET",
                    platform: "x",
                    outcome: rtmp_core::webhook_audit::WebhookOutcome::Rejected,
                    status_code: 400,
                    detail: Some(detail),
                    content_type,
                    headers: &header_list,
                    body: b"",
                });
            return Err(bad_request(detail).into());
        }
    };
    let effective_chat = app.config.get().effective_chat_settings();
    let Some(secret) = effective_chat
        .x_api_secret
        .as_deref()
        .filter(|secret| !secret.is_empty())
    else {
        let detail = "X API secret key is not configured";
        tracing::warn!(
            method = "GET",
            platform = "x",
            status = 400,
            reason = detail,
            "Webhook CRC request rejected"
        );
        app.webhook_audit
            .record(rtmp_core::webhook_audit::WebhookAuditRecord {
                method: "GET",
                platform: "x",
                outcome: rtmp_core::webhook_audit::WebhookOutcome::Rejected,
                status_code: 400,
                detail: Some(detail),
                content_type,
                headers: &header_list,
                body: b"",
            });
        return Err(bad_request(detail).into());
    };
    let response_token = match rtmp_core::chat::x::response_token(&query.crc_token, secret) {
        Ok(token) => token,
        Err(error) => {
            let reason = format!("Failed to compute CRC response: {error:#}");
            tracing::error!(
                method = "GET",
                platform = "x",
                status = 500,
                reason = %reason,
                "Webhook CRC request failed"
            );
            app.webhook_audit
                .record(rtmp_core::webhook_audit::WebhookAuditRecord {
                    method: "GET",
                    platform: "x",
                    outcome: rtmp_core::webhook_audit::WebhookOutcome::Error,
                    status_code: 500,
                    detail: Some(&reason),
                    content_type,
                    headers: &header_list,
                    body: b"",
                });
            return Err(internal_server_error(topcoat::Error::from_anyhow(error)).into());
        }
    };
    let detail = "CRC challenge verified";
    tracing::info!(
        method = "GET",
        platform = "x",
        status = 200,
        detail,
        "Webhook CRC challenge verified"
    );
    app.webhook_audit
        .record(rtmp_core::webhook_audit::WebhookAuditRecord {
            method: "GET",
            platform: "x",
            outcome: rtmp_core::webhook_audit::WebhookOutcome::Accepted,
            status_code: 200,
            detail: Some(detail),
            content_type,
            headers: &header_list,
            body: b"",
        });
    Json(WebhookCrcResponse { response_token }).into_response(cx)
}

async fn reject_webhook_method(cx: &Cx) -> Result<Response> {
    let app: &AppHandle = context(cx);
    let req_method = topcoat::router::request::method(cx).as_str().to_owned();
    let header_list = collect_request_headers(cx);
    let content_type = header_list
        .iter()
        .find(|(name, _)| name == "content-type")
        .map(|(_, value)| value.as_str());
    let detail = "Unsupported HTTP method";
    tracing::warn!(
        method = %req_method,
        platform = "unknown",
        status = 405,
        content_type = content_type.unwrap_or(""),
        reason = detail,
        "Webhook request rejected"
    );
    app.webhook_audit
        .record(rtmp_core::webhook_audit::WebhookAuditRecord {
            method: &req_method,
            platform: "unknown",
            outcome: rtmp_core::webhook_audit::WebhookOutcome::Rejected,
            status_code: topcoat::router::StatusCode::METHOD_NOT_ALLOWED.as_u16(),
            detail: Some(detail),
            content_type,
            headers: &header_list,
            body: b"",
        });
    (
        topcoat::router::StatusCode::METHOD_NOT_ALLOWED,
        [(topcoat::router::header::ALLOW, "GET, POST")],
        detail,
    )
        .into_response(cx)
}

#[route(PUT "/api/webhook")]
async fn webhook_put(cx: &Cx) -> Result<Response> {
    reject_webhook_method(cx).await
}

#[route(PATCH "/api/webhook")]
async fn webhook_patch(cx: &Cx) -> Result<Response> {
    reject_webhook_method(cx).await
}

#[route(DELETE "/api/webhook")]
async fn webhook_delete(cx: &Cx) -> Result<Response> {
    reject_webhook_method(cx).await
}

#[route(OPTIONS "/api/webhook")]
async fn webhook_options(cx: &Cx) -> Result<Response> {
    reject_webhook_method(cx).await
}

topcoat::router::path_param!(target_id);

#[derive(Debug, Deserialize)]
struct OAuthCallbackQuery {
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CategorySearchQuery {
    target_id: String,
    #[serde(default)]
    q: String,
}

#[derive(Debug, Deserialize)]
struct UpdateStreamInfoRequest {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    categories: std::collections::HashMap<String, String>,
    #[serde(default)]
    target_ids: Option<Vec<String>>,
}

#[derive(Debug, Serialize)]
struct UpdateStreamInfoResponse {
    results: Vec<rtmp_core::platforms::PlatformUpdateResult>,
}

pub(crate) fn oauth_redirect_uri_for_request(
    cx: &Cx,
    server: &rtmp_core::config::ServerSettings,
) -> String {
    oauth_redirect_uri_for_headers(headers(cx), server)
}

fn oauth_redirect_uri_for_headers(
    request_headers: &topcoat::router::HeaderMap,
    server: &rtmp_core::config::ServerSettings,
) -> String {
    if server
        .public_base_url
        .as_deref()
        .is_some_and(|url| !url.trim().is_empty())
    {
        return server.oauth_redirect_uri();
    }

    if let Some(origin) = origin_from_request_headers(request_headers) {
        return format!("{origin}/api/oauth/callback");
    }

    server.oauth_redirect_uri()
}

fn origin_from_request_headers(request_headers: &topcoat::router::HeaderMap) -> Option<String> {
    let forwarded = request_headers
        .get(topcoat::router::header::FORWARDED)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next());

    let forwarded_param = |key: &str| -> Option<String> {
        let entry = forwarded?;
        for part in entry.split(';') {
            let (k, v) = part.trim().split_once('=')?;
            if k.trim().eq_ignore_ascii_case(key) {
                let unquoted = v.trim().trim_matches('"').trim();
                if !unquoted.is_empty() {
                    return Some(unquoted.to_string());
                }
            }
        }
        None
    };

    let host = request_headers
        .get("x-forwarded-host")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .or_else(|| forwarded_param("host"))
        .or_else(|| {
            request_headers
                .get(topcoat::router::header::HOST)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        })?;

    let proto = request_headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_ascii_lowercase)
        .or_else(|| forwarded_param("proto").map(|p| p.to_ascii_lowercase()))
        .unwrap_or_else(|| "http".to_string());

    if !matches!(proto.as_str(), "http" | "https") {
        return None;
    }

    Some(format!("{proto}://{host}"))
}

#[route(GET "/api/targets/{target_id}/oauth/start")]
async fn oauth_start(cx: &Cx) -> Result<Response> {
    let app: &AppHandle = context(cx);
    let target_id = target_id(cx);
    let redirect_uri = oauth_redirect_uri_for_request(cx, &app.config.get().server);
    let authorize_url = match app.start_target_oauth(target_id, Some(&redirect_uri)) {
        Ok(url) => url,
        Err(error) => return Err(bad_request(error.to_string()).into()),
    };
    (
        topcoat::router::StatusCode::SEE_OTHER,
        [
            (topcoat::router::header::LOCATION, authorize_url),
            (
                topcoat::router::header::CACHE_CONTROL,
                "no-store, private".to_string(),
            ),
        ],
    )
        .into_response(cx)
}

#[route(GET "/api/oauth/callback")]
async fn oauth_callback(cx: &Cx) -> Result<Response> {
    let app: &AppHandle = context(cx);
    let query = match parse_query_params::<OAuthCallbackQuery>(cx) {
        Ok(q) => q,
        Err(_) => {
            return redirect_with_oauth_error(cx, "Invalid OAuth callback query parameters");
        }
    };

    if let Some(err) = query.error.as_deref().filter(|e| !e.trim().is_empty()) {
        let message = query
            .error_description
            .as_deref()
            .filter(|d| !d.trim().is_empty())
            .unwrap_or(err);
        return redirect_with_oauth_error(cx, message);
    }

    let Some(state) = query.state.as_deref().filter(|s| !s.trim().is_empty()) else {
        return redirect_with_oauth_error(cx, "OAuth callback is missing state");
    };
    let Some(code) = query.code.as_deref().filter(|c| !c.trim().is_empty()) else {
        return redirect_with_oauth_error(cx, "OAuth callback is missing authorization code");
    };

    match app.complete_oauth_callback(state, code).await {
        Ok(status) => {
            let mut location = reqwest::Url::parse("http://localhost/targets").unwrap();
            location
                .query_pairs_mut()
                .append_pair("oauth_connected", &status.target_id);
            let target = format!(
                "{}?{}",
                location.path(),
                location.query().unwrap_or_default()
            );
            (
                topcoat::router::StatusCode::SEE_OTHER,
                [
                    (topcoat::router::header::LOCATION, target),
                    (
                        topcoat::router::header::CACHE_CONTROL,
                        "no-store, private".to_string(),
                    ),
                ],
            )
                .into_response(cx)
        }
        Err(error) => {
            tracing::warn!("OAuth callback failed: {error:#}");
            redirect_with_oauth_error(cx, &format!("{error:#}"))
        }
    }
}

fn redirect_with_oauth_error(cx: &Cx, message: &str) -> Result<Response> {
    let mut location = reqwest::Url::parse("http://localhost/targets").unwrap();
    location
        .query_pairs_mut()
        .append_pair("oauth_error", message);
    let target = format!(
        "{}?{}",
        location.path(),
        location.query().unwrap_or_default()
    );
    (
        topcoat::router::StatusCode::SEE_OTHER,
        [
            (topcoat::router::header::LOCATION, target),
            (
                topcoat::router::header::CACHE_CONTROL,
                "no-store, private".to_string(),
            ),
        ],
    )
        .into_response(cx)
}

#[route(DELETE "/api/targets/{target_id}/oauth")]
async fn oauth_disconnect(cx: &Cx) -> Result<Response> {
    let app: &AppHandle = context(cx);
    let target_id = target_id(cx);
    if let Err(error) = app.disconnect_target_oauth(target_id).await {
        return Err(internal_server_error(topcoat::Error::from_anyhow(error)).into());
    }
    topcoat::router::StatusCode::NO_CONTENT.into_response(cx)
}

#[route(GET "/api/stream-info/categories")]
async fn search_stream_categories(cx: &Cx) -> Result<Response> {
    let app: &AppHandle = context(cx);
    let query = match parse_query_params::<CategorySearchQuery>(cx) {
        Ok(q) => q,
        Err(_) => return Err(bad_request("Missing target_id query parameter").into()),
    };
    let categories = match app
        .search_target_categories(&query.target_id, &query.q)
        .await
    {
        Ok(categories) => categories,
        Err(error) => return Err(bad_request(format!("{error:#}")).into()),
    };
    (
        [(topcoat::router::header::CACHE_CONTROL, "no-store")],
        Json(categories),
    )
        .into_response(cx)
}

#[route(
    POST "/api/stream-info",
    with(topcoat::router::BodyLimit::max(MAX_POLL_BODY_SIZE))
)]
async fn update_stream_info_route(cx: &Cx, body: Bytes) -> Result<Response> {
    let app: &AppHandle = context(cx);
    let request: UpdateStreamInfoRequest = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(_) => return Err(bad_request("Invalid stream info JSON payload").into()),
    };
    let results = app
        .update_stream_info(
            request.title,
            &request.categories,
            request.target_ids.as_deref(),
        )
        .await;
    (
        [(topcoat::router::header::CACHE_CONTROL, "no-store")],
        Json(UpdateStreamInfoResponse { results }),
    )
        .into_response(cx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};
    use topcoat_asset::{Bundler, BundlerConfig};

    static TEST_PORT_COUNTER: AtomicU64 = AtomicU64::new(45000);
    static ASSET_BUNDLE: OnceLock<AssetBundle> = OnceLock::new();

    fn test_asset_bundle() -> AssetBundle {
        let _ = rtmp_core::log_buffer::init();
        ASSET_BUNDLE
            .get_or_init(|| {
                let test_exe =
                    std::env::current_exe().expect("test executable path should be available");
                let binary = std::fs::read(test_exe).expect("test executable should be readable");
                let bundle_dir = std::env::temp_dir()
                    .join(format!("rtmp-proxy-test-assets-{}", std::process::id()));
                Bundler::new(&BundlerConfig::new())
                    .bundle(&binary, &bundle_dir)
                    .expect("test assets should bundle");
                AssetBundle::load_dir(bundle_dir).expect("test asset bundle should load")
            })
            .clone()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn events_page_renders_on_a_default_worker_stack() {
        let temp_dir = std::env::temp_dir().join(format!(
            "rtmp-events-page-test-{}-{}",
            std::process::id(),
            TEST_PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let (config, _) = rtmp_core::config::ConfigHandle::open(&temp_dir.join("config.sqlite3"))
            .await
            .unwrap();
        let app = AppHandle::new(Arc::default(), config, reqwest::Client::new(), 1935)
            .await
            .unwrap();
        let router = Router::builder()
            .discover()
            .assets(test_asset_bundle())
            .with(app)
            .layer(topcoat::runtime::RuntimeLayer::new())
            .build();

        tokio::spawn(async move {
            let response = router
                .handle(
                    topcoat::router::request::Request::builder()
                        .uri("/events")
                        .body(topcoat::router::Body::empty())
                        .unwrap(),
                )
                .await;
            assert_eq!(response.status(), topcoat::router::StatusCode::OK);
            let body = topcoat::router::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let html = std::str::from_utf8(&body).unwrap();
            assert!(html.contains("id=\"chat-automations\""));
            assert!(html.contains(">Variables</button>"));
            assert!(!html.contains("No variables configured."));
            assert!(html.contains("lg:grid-cols-2"));
            assert!(html.contains("id=\"scripting-reference\""));
            assert!(html.contains("id=\"scripting-reference-body\""));
            assert!(html.contains("aria-expanded=\"true\""));
            assert!(html.contains("overlay.show"));
            assert!(html.contains("discord.send"));
            assert!(html.contains("http.post"));
            assert!(html.contains("stream.started"));
        })
        .await
        .unwrap();

        std::fs::remove_dir_all(temp_dir).unwrap();
    }

    #[tokio::test]
    async fn overlay_routes_are_registered_and_serve_html() {
        let temp_dir = std::env::temp_dir().join(format!(
            "rtmp-overlay-test-{}-{}",
            std::process::id(),
            TEST_PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::create_dir_all(&temp_dir);
        let config_path = temp_dir.join("config.sqlite3");
        let client = reqwest::Client::new();
        let (config_handle, _config) = rtmp_core::config::ConfigHandle::open(&config_path)
            .await
            .unwrap();
        let metrics = Arc::new(rtmp_core::metrics::Metrics::default());
        let app_handle = AppHandle::new(metrics, config_handle, client.clone(), 1935)
            .await
            .unwrap();

        let app = Router::builder()
            .discover()
            .assets(test_asset_bundle())
            .with(app_handle.clone())
            .layer(topcoat::runtime::RuntimeLayer::new())
            .build();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = topcoat::serve(listener, app).await;
        });

        let mut overlay_config = app_handle.config.get().as_ref().clone();
        overlay_config.web_auth.overlay_token = "overlay-token-for-tests".into();
        app_handle
            .config
            .import(&serde_json::to_vec(&overlay_config).unwrap())
            .await
            .unwrap();

        app_handle
            .chat
            .enqueue(rtmp_core::chat::IncomingChatMessage {
                source: rtmp_core::chat::Source::Twitch,
                external_id: "test1".into(),
                author: "TestViewer".into(),
                user_id: None,
                text: "OBS overlay test message".into(),
                parts: Vec::new(),
                avatar_url: None,
                sent_at: None,
            })
            .await
            .unwrap();

        let resp1 = client
            .get(format!(
                "http://{local_addr}/overlay/chat?key=overlay-token-for-tests"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp1.status(), reqwest::StatusCode::OK);
        let body1 = resp1.text().await.unwrap();
        assert!(body1.contains("RTMP-Manager Chat Overlay"));
        assert!(body1.contains("TestViewer"));
        assert!(body1.contains("OBS overlay test message"));
        assert!(body1.contains("data-source=\"twitch\""));

        let overlay_without_key = client
            .get(format!("http://{local_addr}/overlay/chat"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            overlay_without_key.status(),
            reqwest::StatusCode::UNAUTHORIZED
        );

        let mut authed_config = app_handle.config.get().as_ref().clone();
        authed_config.web_auth.backup_passphrase_hash =
            rtmp_core::backup::hash_passphrase("a separate backup passphrase").unwrap();
        authed_config.web_auth.username = "admin".into();
        authed_config.web_auth.password = "secretpassword123".into();
        app_handle
            .config
            .import(&serde_json::to_vec(&authed_config).unwrap())
            .await
            .unwrap();

        for (origin, passphrase, expected) in [
            (
                None,
                "a separate backup passphrase",
                reqwest::StatusCode::FORBIDDEN,
            ),
            (
                Some("https://attacker.example".to_owned()),
                "a separate backup passphrase",
                reqwest::StatusCode::FORBIDDEN,
            ),
            (
                Some(format!("http://{local_addr}")),
                "wrong",
                reqwest::StatusCode::BAD_REQUEST,
            ),
            (
                Some(format!("http://{local_addr}")),
                "a separate backup passphrase",
                reqwest::StatusCode::OK,
            ),
        ] {
            let mut request = client
                .post(format!("http://{local_addr}/api/config/export-secrets"))
                .basic_auth("admin", Some("secretpassword123"))
                .form(&[("passphrase", passphrase)]);
            if let Some(origin) = origin {
                request = request.header("Origin", origin);
            }
            let response = request.send().await.unwrap();
            assert_eq!(response.status(), expected);
            if expected == reqwest::StatusCode::OK {
                assert_eq!(response.headers()["cache-control"], "no-store, private");
                assert_eq!(
                    response.headers()["content-disposition"],
                    "attachment; filename=rtmp-config.json.age"
                );
                let bytes = response.bytes().await.unwrap();
                assert!(bytes.starts_with(b"age-encryption.org/v1"));
                assert!(!String::from_utf8_lossy(&bytes).contains("secretpassword123"));
            }
        }

        let unauthed_dashboard = client
            .get(format!("http://{local_addr}/chat"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            unauthed_dashboard.status(),
            reqwest::StatusCode::UNAUTHORIZED
        );

        let overlay_no_auth = client
            .get(format!("http://{local_addr}/overlay/chat"))
            .send()
            .await
            .unwrap();
        assert_eq!(overlay_no_auth.status(), reqwest::StatusCode::UNAUTHORIZED);
        let overlay_body = client
            .get(format!(
                "http://{local_addr}/overlay/chat?key=overlay-token-for-tests"
            ))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(overlay_body.contains("RTMP-Manager Chat Overlay"));
        assert!(overlay_body.contains("TestViewer"));

        let chat_api = client
            .get(format!(
                "http://{local_addr}/api/chat?key=overlay-token-for-tests"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(chat_api.status(), reqwest::StatusCode::UNAUTHORIZED);

        let shared_events = client
            .get(format!(
                "http://{local_addr}/api/metrics/events?key=overlay-token-for-tests"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(shared_events.status(), reqwest::StatusCode::UNAUTHORIZED);

        let overlay_events_response = client
            .get(format!(
                "http://{local_addr}/api/overlay/events?key=overlay-token-for-tests"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(overlay_events_response.status(), reqwest::StatusCode::OK);

        for path in ["/overlay/alerts", "/api/alerts/events"] {
            let denied = client
                .get(format!("http://{local_addr}{path}"))
                .send()
                .await
                .unwrap();
            assert_eq!(denied.status(), reqwest::StatusCode::UNAUTHORIZED);
            let allowed = client
                .get(format!(
                    "http://{local_addr}{path}?key=overlay-token-for-tests"
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(allowed.status(), reqwest::StatusCode::OK);
        }
        let upload_body = "--media-test\r\nContent-Disposition: form-data; name=\"media\"; filename=\"winner.gif\"\r\nContent-Type: image/gif\r\n\r\nGIF89aexample\r\n--media-test--\r\n";
        let denied = client
            .post(format!(
                "http://{local_addr}/api/alerts/media?key=overlay-token-for-tests"
            ))
            .header("Content-Type", "multipart/form-data; boundary=media-test")
            .body(upload_body)
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), reqwest::StatusCode::UNAUTHORIZED);
        let uploaded = client
            .post(format!("http://{local_addr}/api/alerts/media"))
            .basic_auth("admin", Some("secretpassword123"))
            .header("Content-Type", "multipart/form-data; boundary=media-test")
            .body(upload_body)
            .send()
            .await
            .unwrap();
        assert_eq!(uploaded.status(), reqwest::StatusCode::OK);
        let repeat_url =
            format!("http://{local_addr}/api/alerts/media/repeats?name=winner.gif&allow=false");
        let denied = client
            .post(&repeat_url)
            .query(&[("key", "overlay-token-for-tests")])
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), reqwest::StatusCode::UNAUTHORIZED);
        let updated = client
            .post(&repeat_url)
            .basic_auth("admin", Some("secretpassword123"))
            .send()
            .await
            .unwrap();
        assert_eq!(updated.status(), reqwest::StatusCode::OK);
        assert!(
            updated
                .text()
                .await
                .unwrap()
                .contains("title=\"Allow repeats\"")
        );
        for auth_with_token in [true, false] {
            let mut request = client.get(format!(
                "http://{local_addr}/api/alerts/media?name=winner.gif"
            ));
            if auth_with_token {
                request = request.query(&[("key", "overlay-token-for-tests")]);
            } else {
                request = request.basic_auth("admin", Some("secretpassword123"));
            }
            let response = request.send().await.unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::OK);
            assert_eq!(response.headers()["content-type"], "image/gif");
            assert_eq!(response.headers()["cache-control"], "private, no-cache");
            let etag = response.headers()["etag"].to_str().unwrap().to_owned();
            assert_eq!(response.bytes().await.unwrap().as_ref(), b"GIF89aexample");

            let mut revalidated = client
                .get(format!(
                    "http://{local_addr}/api/alerts/media?name=winner.gif"
                ))
                .header(reqwest::header::IF_NONE_MATCH, &etag);
            if auth_with_token {
                revalidated = revalidated.query(&[("key", "overlay-token-for-tests")]);
            } else {
                revalidated = revalidated.basic_auth("admin", Some("secretpassword123"));
            }
            let cached = revalidated.send().await.unwrap();
            assert_eq!(cached.status(), reqwest::StatusCode::NOT_MODIFIED);
            assert_eq!(cached.headers()["etag"], etag);
            assert!(cached.bytes().await.unwrap().is_empty());
        }
        let denied = client
            .get(format!(
                "http://{local_addr}/api/alerts/media?name=winner.gif"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), reqwest::StatusCode::UNAUTHORIZED);
        let library = client
            .get(format!("http://{local_addr}/events"))
            .basic_auth("admin", Some("secretpassword123"))
            .send()
            .await
            .unwrap();
        let library_html = library.text().await.unwrap();
        assert!(library_html.contains("winner.gif"));
        assert!(!library_html.contains("capacity used"));
        assert!(!library_html.contains("/ 100"));
        let upload_pos = library_html.find("alert-media-upload").unwrap();
        let overlay_pos = library_html.find("OBS Overlay").unwrap();
        assert!(overlay_pos < upload_pos);
        assert!(library_html.contains("role=\"tooltip\""));
        assert!(library_html.contains("peer-hover/upload:block"));

        server_task.abort();
        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[tokio::test]
    async fn pomodoro_focus_survives_page_refresh() {
        let temp_dir = std::env::temp_dir().join(format!(
            "rtmp-pomodoro-refresh-{}-{}",
            std::process::id(),
            TEST_PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::create_dir_all(&temp_dir);
        let config_path = temp_dir.join("config.sqlite3");
        let client = reqwest::Client::new();
        let (config_handle, _config) = rtmp_core::config::ConfigHandle::open(&config_path)
            .await
            .unwrap();
        let metrics = Arc::new(rtmp_core::metrics::Metrics::default());
        let app_handle = AppHandle::new(metrics, config_handle, client.clone(), 1935)
            .await
            .unwrap();

        let app = Router::builder()
            .discover()
            .assets(test_asset_bundle())
            .with(app_handle.clone())
            .layer(topcoat::runtime::RuntimeLayer::new())
            .build();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = topcoat::serve(listener, app).await;
        });

        let start = client
            .post(format!("http://{local_addr}/api/chat/pomodoro"))
            .header("Content-Type", "application/json")
            .body(r#"{"duration_minutes":25,"message":"Deep work"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(start.status(), reqwest::StatusCode::OK);

        let first_load = client
            .get(format!("http://{local_addr}/chat"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(
            first_load.contains("chat-pomodoro-status"),
            "first load should render the focus panel"
        );

        let second_load = client
            .get(format!("http://{local_addr}/chat"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(
            second_load.contains("chat-pomodoro-status"),
            "refresh must preserve focus mode"
        );

        server_task.abort();
        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[tokio::test]
    async fn test_chat_endpoint_and_acknowledge_flow() {
        let temp_dir = std::env::temp_dir().join(format!(
            "rtmp-chat-test-{}-{}",
            std::process::id(),
            TEST_PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::create_dir_all(&temp_dir);
        let config_path = temp_dir.join("config.sqlite3");
        let client = reqwest::Client::new();
        let (config_handle, _config) = rtmp_core::config::ConfigHandle::open(&config_path)
            .await
            .unwrap();
        let metrics = Arc::new(rtmp_core::metrics::Metrics::default());
        let app_handle = AppHandle::new(metrics, config_handle, client.clone(), 1935)
            .await
            .unwrap();

        let app = Router::builder()
            .discover()
            .assets(test_asset_bundle())
            .with(app_handle.clone())
            .layer(topcoat::runtime::RuntimeLayer::new())
            .build();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = topcoat::serve(listener, app).await;
        });

        for path_and_limit in [
            ("/api/config", MAX_CONFIG_BODY_SIZE),
            ("/api/config/import", MAX_CONFIG_IMPORT_BODY_SIZE),
            ("/api/chat/test", MAX_CHAT_TEST_BODY_SIZE),
        ] {
            let response = client
                .post(format!("http://{local_addr}{}", path_and_limit.0))
                .body(vec![b'x'; path_and_limit.1 + 1])
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);
        }

        let html_content = client
            .get(format!("http://{local_addr}/comms"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();

        assert!(html_content.contains("<title>Comms · RTMP Manager</title>"));
        assert!(html_content.contains("chat-test-button"));
        assert!(html_content.contains("/api/chat/test-message"));
        assert!(!html_content.contains("id=\"chat-automations\""));
        assert!(!html_content.contains("id=\"webhook-audit\""));

        let events_html = client
            .get(format!("http://{local_addr}/events"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(events_html.contains("<title>Events · RTMP Manager</title>"));
        assert!(events_html.contains("id=\"chat-automations\""));
        assert!(events_html.contains(">Variables</button>"));
        assert!(events_html.contains("Name"));
        assert!(events_html.contains("Event type"));
        assert!(events_html.contains("Pattern"));
        assert!(!events_html.contains("data-automation-log"));
        assert!(!events_html.contains("id=\"webhook-audit\""));

        let logs_html = client
            .get(format!("http://{local_addr}/logs"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(logs_html.contains("id=\"logs-tab-system\""));
        assert!(logs_html.contains("id=\"logs-tab-handlers\""));
        assert!(logs_html.contains("id=\"logs-tab-webhooks\""));
        assert!(logs_html.contains("SYSTEM LOG"));
        assert!(logs_html.contains("HANDLERS LOG"));
        assert!(logs_html.contains("WEBHOOK LOGS"));
        assert!(!logs_html.contains("SYSTEM LOG //"));
        assert!(logs_html.contains("data-automation-log"));
        assert!(logs_html.contains("id=\"webhook-audit\""));
        let resp = client
            .post(format!("http://{local_addr}/api/chat/test"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let snapshot: rtmp_core::chat::ChatInboxSnapshot = resp.json().await.unwrap();
        assert_eq!(snapshot.messages.len(), 1);
        let message_id = snapshot.messages[0].id;

        let custom_resp = client
            .post(format!("http://{local_addr}/api/chat/test"))
            .header("Content-Type", "application/json")
            .body(r#"{"source":"twitch","author":"CustomTester","text":"Testing custom text"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(custom_resp.status(), reqwest::StatusCode::OK);
        let snapshot: rtmp_core::chat::ChatInboxSnapshot = custom_resp.json().await.unwrap();
        assert_eq!(snapshot.messages.len(), 2);

        let ack_resp = client
            .post(format!("http://{local_addr}/api/chat/acknowledge"))
            .header("Content-Type", "application/json")
            .body(format!(r#"{{"id":{message_id}}}"#))
            .send()
            .await
            .unwrap();
        assert_eq!(ack_resp.status(), reqwest::StatusCode::NO_CONTENT);
        let snapshot_after_ack: rtmp_core::chat::ChatInboxSnapshot = client
            .get(format!("http://{local_addr}/api/chat"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(snapshot_after_ack.messages.len(), 1);
        assert_eq!(snapshot_after_ack.messages[0].author, "CustomTester");
        assert_eq!(snapshot_after_ack.messages[0].text, "Testing custom text");

        let proc_resp = client
            .post(format!("http://{local_addr}/api/chat/test-message"))
            .header("Content-Type", "application/json")
            .body("[]")
            .send()
            .await
            .unwrap();
        assert_eq!(proc_resp.status(), reqwest::StatusCode::OK);

        // Verify signed non-chat X webhook is audited and accepted by /api/webhook.
        let mut x_config = app_handle.config.get().as_ref().clone();
        x_config.chat.x_webhook_enabled = true;
        x_config.chat.x_api_secret = Some("webhook-test-secret".into());
        app_handle
            .config
            .import(&serde_json::to_vec(&x_config).unwrap())
            .await
            .unwrap();
        let webhook_body = r#"{"data":{"event_uuid":"evt-x-1","event_type":"follow","payload":{"message_id":"m1","message":"hi","author":{"data":{"id":"u1","username":"Follower"}}}}}"#;
        let signature =
            rtmp_core::chat::x::response_token(webhook_body, "webhook-test-secret").unwrap();
        let webhook_resp = client
            .post(format!("http://{local_addr}/api/webhook"))
            .header("Content-Type", "application/json")
            .header("x-twitter-webhooks-signature", signature)
            .body(webhook_body)
            .send()
            .await
            .unwrap();
        assert_eq!(webhook_resp.status(), reqwest::StatusCode::OK);
        let audit_entries = app_handle.webhook_audit.snapshot();
        assert_eq!(audit_entries.len(), 1);
        assert_eq!(audit_entries[0].platform, "x");

        server_task.abort();
        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[tokio::test]
    async fn test_add_target_when_no_targets_configured() {
        let temp_dir = std::env::temp_dir().join(format!(
            "rtmp-add-target-test-{}-{}",
            std::process::id(),
            TEST_PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::create_dir_all(&temp_dir);
        let config_path = temp_dir.join("config.sqlite3");
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let (config_handle, _config) = rtmp_core::config::ConfigHandle::open(&config_path)
            .await
            .unwrap();
        assert!(config_handle.get().targets.is_empty());

        let metrics = Arc::new(rtmp_core::metrics::Metrics::default());
        let app_handle = AppHandle::new(metrics, config_handle, client.clone(), 1935)
            .await
            .unwrap();

        let app = Router::builder()
            .discover()
            .assets(test_asset_bundle())
            .with(app_handle.clone())
            .layer(topcoat::runtime::RuntimeLayer::new())
            .build();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = topcoat::serve(listener, app).await;
        });

        let response = client
            .post(format!("http://{local_addr}/api/config"))
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body("return_to=%2Ftargets&action=add_target")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::SEE_OTHER);
        assert_eq!(
            response
                .headers()
                .get("location")
                .and_then(|value| value.to_str().ok()),
            Some("/targets")
        );

        let updated = app_handle.config.get();
        assert_eq!(updated.targets.len(), 1);
        assert_eq!(updated.targets[0].name, "New Target");
        assert!(!updated.targets[0].enabled);

        server_task.abort();
        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[tokio::test]
    async fn api_config_export_and_import_round_trips_automations_and_media() {
        let temp_dir = std::env::temp_dir().join(format!(
            "rtmp-config-bundle-test-{}-{}",
            std::process::id(),
            TEST_PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::create_dir_all(&temp_dir);
        let config_path = temp_dir.join("config.sqlite3");
        let client = reqwest::Client::new();
        let (config_handle, _config) = rtmp_core::config::ConfigHandle::open(&config_path)
            .await
            .unwrap();
        let metrics = Arc::new(rtmp_core::metrics::Metrics::default());
        let app_handle = AppHandle::new(metrics, config_handle, client.clone(), 1935)
            .await
            .unwrap();

        let app = Router::builder()
            .discover()
            .assets(test_asset_bundle())
            .with(app_handle.clone())
            .layer(topcoat::runtime::RuntimeLayer::new())
            .build();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = topcoat::serve(listener, app).await;
        });

        app_handle
            .chat
            .save_automation(
                None,
                rtmp_core::chat::automations::AutomationDefinition {
                    name: "Wave".into(),
                    trigger: rtmp_core::chat::automations::AutomationTrigger::Chat,
                    pattern: "^!wave$".into(),
                    script: "let out = \"wave\";".into(),
                    enabled: true,
                    consume: false,
                },
            )
            .await
            .unwrap();
        rtmp_core::chat::automations::alerts::upload(
            app_handle.config.database(),
            "wave.gif".into(),
            b"GIF89awave",
        )
        .await
        .unwrap();
        rtmp_core::chat::automations::alerts::set_allow_repeats(
            app_handle.config.database(),
            "wave.gif",
            false,
        )
        .await
        .unwrap();

        let exported_bytes = client
            .get(format!("http://{local_addr}/api/config"))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let exported: rtmp_core::config::ConfigExport =
            serde_json::from_slice(&exported_bytes).unwrap();
        assert_eq!(exported.automations.len(), 1);
        assert_eq!(exported.automations[0].name, "Wave");
        assert_eq!(exported.media.len(), 1);
        assert_eq!(exported.media[0].name, "wave.gif");
        assert!(!exported.media[0].allow_repeats);

        // Delete both from the live instance, then re-import via POST /api/config/import.
        let snapshot = app_handle.chat.automations().await.unwrap();
        app_handle
            .chat
            .delete_automation(snapshot.automations[0].id)
            .await
            .unwrap();
        rtmp_core::chat::automations::alerts::delete(app_handle.config.database(), "wave.gif")
            .await
            .unwrap();
        assert!(
            app_handle
                .chat
                .automations()
                .await
                .unwrap()
                .automations
                .is_empty()
        );

        let import_response = client
            .post(format!("http://{local_addr}/api/config/import"))
            .header("Content-Type", "application/json")
            .body(exported_bytes)
            .send()
            .await
            .unwrap();
        assert_eq!(import_response.status(), reqwest::StatusCode::NO_CONTENT);

        let restored_automations = app_handle.chat.automations().await.unwrap();
        assert_eq!(restored_automations.automations.len(), 1);
        assert_eq!(restored_automations.automations[0].definition.name, "Wave");

        let media_response = client
            .get(format!(
                "http://{local_addr}/api/alerts/media?name=wave.gif"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(media_response.status(), reqwest::StatusCode::OK);
        assert_eq!(media_response.headers()["content-type"], "image/gif");
        assert_eq!(
            media_response.bytes().await.unwrap().as_ref(),
            b"GIF89awave"
        );

        server_task.abort();
        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[tokio::test]
    async fn test_stream_button_does_not_submit_to_redirecting_form_action() {
        let temp_dir = std::env::temp_dir().join(format!(
            "rtmp-test-stream-button-{}-{}",
            std::process::id(),
            TEST_PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::create_dir_all(&temp_dir);
        let config_path = temp_dir.join("config.sqlite3");
        let client = reqwest::Client::new();
        let (config_handle, _config) = rtmp_core::config::ConfigHandle::open(&config_path)
            .await
            .unwrap();
        let metrics = Arc::new(rtmp_core::metrics::Metrics::default());
        let app_handle = AppHandle::new(metrics, config_handle, client.clone(), 1935)
            .await
            .unwrap();

        let app = Router::builder()
            .discover()
            .assets(test_asset_bundle())
            .with(app_handle)
            .layer(topcoat::runtime::RuntimeLayer::new())
            .build();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = topcoat::serve(listener, app).await;
        });

        for path in ["/settings", "/targets"] {
            let body = client
                .get(format!("http://{local_addr}{path}"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            assert!(body.contains("Test Stream"));
            assert!(
                !body.contains("formaction=\"/api/test-stream\""),
                "{path} should trigger test streams via procedure instead of form navigation"
            );
        }

        server_task.abort();
        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[tokio::test]
    async fn preview_page_emits_wire_state_and_serves_hls_files() {
        let temp_dir = std::env::temp_dir().join(format!(
            "rtmp-preview-state-{}-{}",
            std::process::id(),
            TEST_PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::create_dir_all(&temp_dir);
        let config_path = temp_dir.join("config.sqlite3");
        let client = reqwest::Client::new();
        let (config_handle, _config) = rtmp_core::config::ConfigHandle::open(&config_path)
            .await
            .unwrap();
        let metrics = Arc::new(rtmp_core::metrics::Metrics::default());
        let app_handle = AppHandle::new(metrics, config_handle, client.clone(), 1935)
            .await
            .unwrap();

        let app = Router::builder()
            .discover()
            .assets(test_asset_bundle())
            .with(app_handle.clone())
            .layer(topcoat::runtime::RuntimeLayer::new())
            .build();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = topcoat::serve(listener, app).await;
        });

        let body = client
            .get(format!("http://{local_addr}/preview"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(
            body.contains("data-preview-state=\"offline\""),
            "preview page must emit snake_case wire state for stream-preview.js, got: {}",
            body.lines()
                .find(|line| line.contains("data-preview-state"))
                .unwrap_or("<missing>")
        );

        // Verify HLS playlist (with cache-busting query param) and TS segment serving.
        let playlist_path = app_handle.stream.preview_file("index.m3u8").unwrap();
        let segment_path = app_handle.stream.preview_file("segment_000000.ts").unwrap();
        tokio::fs::write(
            &playlist_path,
            b"#EXTM3U\n#EXTINF:2.0,\nsegment_000000.ts\n",
        )
        .await
        .unwrap();
        tokio::fs::write(&segment_path, b"fake-ts-payload")
            .await
            .unwrap();

        let playlist_resp = client
            .get(format!(
                "http://{local_addr}/api/preview/index.m3u8?started=12345"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(playlist_resp.status(), reqwest::StatusCode::OK);
        assert_eq!(
            playlist_resp.headers()["content-type"],
            "application/vnd.apple.mpegurl"
        );
        assert_eq!(playlist_resp.headers()["cache-control"], "no-store");
        assert!(playlist_resp.text().await.unwrap().contains("#EXTM3U"));

        let segment_resp = client
            .get(format!("http://{local_addr}/api/preview/segment_000000.ts"))
            .send()
            .await
            .unwrap();
        assert_eq!(segment_resp.status(), reqwest::StatusCode::OK);
        assert_eq!(segment_resp.headers()["content-type"], "video/mp2t");
        assert_eq!(
            segment_resp.bytes().await.unwrap().as_ref(),
            b"fake-ts-payload"
        );

        server_task.abort();
        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[cfg(target_os = "linux")]
    fn count_open_fds_for_path(target: &std::path::Path) -> usize {
        let target_str = target.to_string_lossy();
        let deleted_str = format!("{target_str} (deleted)");
        let Ok(entries) = std::fs::read_dir("/proc/self/fd") else {
            return 0;
        };
        entries
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| std::fs::read_link(entry.path()).ok())
            .filter(|link| {
                let link_str = link.to_string_lossy();
                link_str == target_str || link_str == deleted_str
            })
            .count()
    }

    #[tokio::test]
    async fn preview_file_body_streams_in_bounded_chunks_and_releases_handle() {
        use http_body::Body as _;

        let temp_dir = std::env::temp_dir().join(format!(
            "rtmp-preview-body-unit-{}-{}",
            std::process::id(),
            TEST_PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&temp_dir).unwrap();

        // Multi-chunk file exercises bounded reads, exact size hints, and handle release on EOF.
        let segment_path = temp_dir.join("segment_000001.ts");
        let payload: Vec<u8> = (0..(20 * 1024 + 137))
            .map(|idx| ((idx * 17) & 0xff) as u8)
            .collect();
        tokio::fs::write(&segment_path, &payload).await.unwrap();

        let file = tokio::fs::File::open(&segment_path).await.unwrap();
        let mut body = PreviewFileBody::new(file, payload.len() as u64, 4096);
        assert!(!body.is_end_stream());
        assert_eq!(body.size_hint().exact(), Some(payload.len() as u64));

        let mut received = Vec::with_capacity(payload.len());
        let mut frame_count = 0usize;
        while let Some(frame) =
            std::future::poll_fn(|cx| std::pin::Pin::new(&mut body).poll_frame(cx)).await
        {
            let data = frame.unwrap().into_data().unwrap();
            assert!(!data.is_empty());
            assert!(
                data.len() <= 4096,
                "frame size {} exceeded configured chunk bound 4096",
                data.len()
            );
            received.extend_from_slice(&data);
            frame_count += 1;
            assert_eq!(
                body.size_hint().exact(),
                Some((payload.len() - received.len()) as u64)
            );
        }

        assert!(frame_count >= 6);
        assert_eq!(received, payload);
        assert!(body.is_end_stream());
        assert!(body.file.is_none());

        // Empty file immediately terminates and releases its file handle.
        let empty_path = temp_dir.join("segment_000002.ts");
        tokio::fs::write(&empty_path, b"").await.unwrap();
        let empty_file = tokio::fs::File::open(&empty_path).await.unwrap();
        let mut empty_body = PreviewFileBody::new(empty_file, 0, 4096);
        assert!(empty_body.is_end_stream());
        assert_eq!(empty_body.size_hint().exact(), Some(0));
        assert!(empty_body.file.is_none());
        assert!(
            std::future::poll_fn(|cx| std::pin::Pin::new(&mut empty_body).poll_frame(cx))
                .await
                .is_none()
        );

        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[tokio::test]
    async fn preview_segments_stream_with_policy_rotation_and_disconnect_cleanup() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let temp_dir = std::env::temp_dir().join(format!(
            "rtmp-preview-stream-test-{}-{}",
            std::process::id(),
            TEST_PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let config_path = temp_dir.join("config.sqlite3");
        let client = reqwest::Client::new();
        let (config_handle, _config) = rtmp_core::config::ConfigHandle::open(&config_path)
            .await
            .unwrap();
        let metrics = Arc::new(rtmp_core::metrics::Metrics::default());
        let app_handle = AppHandle::new(metrics, config_handle, client.clone(), 1935)
            .await
            .unwrap();

        let app = Router::builder()
            .discover()
            .assets(test_asset_bundle())
            .with(app_handle.clone())
            .layer(topcoat::runtime::RuntimeLayer::new())
            .build();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = topcoat::serve(listener, app).await;
        });

        // Missing allowlisted and disallowed paths return 404.
        for path in [
            "/api/preview/index.m3u8",
            "/api/preview/segment_999999.ts",
            "/api/preview/segment_.ts",
            "/api/preview/segment_1.m3u8",
            "/api/preview/other.txt",
        ] {
            let resp = client
                .get(format!("http://{local_addr}{path}"))
                .send()
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                reqwest::StatusCode::NOT_FOUND,
                "expected 404 for {path}"
            );
        }

        // Write a multi-chunk segment so slow reads exercise bounded streaming.
        let segment1_path = app_handle.stream.preview_file("segment_000001.ts").unwrap();
        let segment2_path = app_handle.stream.preview_file("segment_000002.ts").unwrap();
        let segment1_bytes: Vec<u8> = (0..(512 * 1024))
            .map(|idx| {
                if idx % 188 == 0 {
                    0x47
                } else {
                    (idx % 251) as u8
                }
            })
            .collect();
        tokio::fs::write(&segment1_path, &segment1_bytes)
            .await
            .unwrap();

        // Start a slow consumer on segment_000001.ts and read only the first chunk.
        let mut slow_resp = client
            .get(format!("http://{local_addr}/api/preview/segment_000001.ts"))
            .send()
            .await
            .unwrap();
        assert_eq!(slow_resp.status(), reqwest::StatusCode::OK);
        assert_eq!(slow_resp.headers()["content-type"], "video/mp2t");
        assert_eq!(slow_resp.headers()["cache-control"], "no-store");
        assert_eq!(
            slow_resp.headers()["content-length"],
            segment1_bytes.len().to_string()
        );
        let first_chunk = slow_resp.chunk().await.unwrap().unwrap();
        assert!(!first_chunk.is_empty());

        // Rotate segment_000001.ts out and write segment_000002.ts while slow_resp is still open.
        tokio::fs::remove_file(&segment1_path).await.unwrap();
        tokio::fs::write(&segment2_path, b"rotated-segment-payload")
            .await
            .unwrap();

        // New requests for the rotated-away segment get 404; new segment gets 200.
        let missing_rotated = client
            .get(format!("http://{local_addr}/api/preview/segment_000001.ts"))
            .send()
            .await
            .unwrap();
        assert_eq!(missing_rotated.status(), reqwest::StatusCode::NOT_FOUND);

        let new_segment = client
            .get(format!("http://{local_addr}/api/preview/segment_000002.ts"))
            .send()
            .await
            .unwrap();
        assert_eq!(new_segment.status(), reqwest::StatusCode::OK);
        assert_eq!(
            new_segment.bytes().await.unwrap().as_ref(),
            b"rotated-segment-payload"
        );

        // The in-flight consumer still finishes reading the complete unlinked segment.
        let mut collected = first_chunk.to_vec();
        while let Some(chunk) = slow_resp.chunk().await.unwrap() {
            collected.extend_from_slice(&chunk);
        }
        assert_eq!(collected, segment1_bytes);
        drop(slow_resp);

        #[cfg(target_os = "linux")]
        {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while count_open_fds_for_path(&segment1_path) > 0
                && tokio::time::Instant::now() < deadline
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(
                count_open_fds_for_path(&segment1_path),
                0,
                "rotated segment file descriptor must be released after stream completes"
            );
        }

        // Verify mid-stream client disconnect releases the segment file handle.
        let segment3_path = app_handle.stream.preview_file("segment_000003.ts").unwrap();
        let segment3_bytes = vec![0x47u8; 8 * 1024 * 1024];
        tokio::fs::write(&segment3_path, &segment3_bytes)
            .await
            .unwrap();

        let mut raw_stream = tokio::net::TcpStream::connect(local_addr).await.unwrap();
        raw_stream
            .write_all(
                b"GET /api/preview/segment_000003.ts HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        let mut prefix = vec![0u8; 1024];
        let n = raw_stream.read(&mut prefix).await.unwrap();
        assert!(n > 0);
        assert!(
            String::from_utf8_lossy(&prefix[..n]).starts_with("HTTP/1.1 200 OK"),
            "expected HTTP 200 response prefix"
        );

        #[cfg(target_os = "linux")]
        assert!(
            count_open_fds_for_path(&segment3_path) >= 1,
            "server should hold an open file descriptor while streaming an 8 MiB segment"
        );

        // Abruptly disconnect the client mid-stream.
        drop(raw_stream);

        #[cfg(target_os = "linux")]
        {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while count_open_fds_for_path(&segment3_path) > 0
                && tokio::time::Instant::now() < deadline
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(
                count_open_fds_for_path(&segment3_path),
                0,
                "segment file descriptor must be released after client disconnect"
            );
        }

        server_task.abort();
        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[tokio::test]
    async fn webhook_audit_records_all_hits_including_failures_and_edge_cases() {
        let temp_dir = std::env::temp_dir().join(format!(
            "rtmp-webhook-audit-test-{}-{}",
            std::process::id(),
            TEST_PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::create_dir_all(&temp_dir);
        let config_path = temp_dir.join("config.sqlite3");
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let (config_handle, _config) = rtmp_core::config::ConfigHandle::open(&config_path)
            .await
            .unwrap();
        let metrics = Arc::new(rtmp_core::metrics::Metrics::default());
        let app_handle = AppHandle::new(metrics, config_handle, client.clone(), 1935)
            .await
            .unwrap();

        let app = Router::builder()
            .discover()
            .assets(test_asset_bundle())
            .with(app_handle.clone())
            .layer(topcoat::runtime::RuntimeLayer::new())
            .build();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = topcoat::serve(listener, app).await;
        });

        let webhook_url = format!("http://{local_addr}/api/webhook");

        // 1. Unsigned POST (random probe) is rejected and still recorded with payload & headers.
        let unsigned_resp = client
            .post(&webhook_url)
            .header("Content-Type", "text/plain")
            .header("Authorization", "Bearer top-secret")
            .header("X-Probe", "hello")
            .body("hello server")
            .send()
            .await
            .unwrap();
        assert_eq!(unsigned_resp.status(), reqwest::StatusCode::BAD_REQUEST);
        let latest = app_handle.webhook_audit.snapshot().remove(0);
        assert_eq!(latest.method, "POST");
        assert_eq!(latest.platform, "unknown");
        assert_eq!(
            latest.outcome,
            rtmp_core::webhook_audit::WebhookOutcome::Rejected
        );
        assert_eq!(latest.status_code, 400);
        assert_eq!(
            latest.detail.as_deref(),
            Some("Webhook signature is missing")
        );
        assert_eq!(latest.payload, "hello server");
        assert!(
            latest
                .headers
                .iter()
                .any(|(k, v)| k == "authorization" && v == "[redacted]")
        );
        assert!(
            latest
                .headers
                .iter()
                .any(|(k, v)| k == "x-probe" && v == "hello")
        );

        // 2. Signed X POST while X webhooks are disabled is rejected and recorded with reason.
        let disabled_resp = client
            .post(&webhook_url)
            .header("Content-Type", "application/json")
            .header("x-twitter-webhooks-signature", "sha256=invalid")
            .body(r#"{"ping":true}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(disabled_resp.status(), reqwest::StatusCode::BAD_REQUEST);
        let latest = app_handle.webhook_audit.snapshot().remove(0);
        assert_eq!(latest.platform, "x");
        assert_eq!(
            latest.outcome,
            rtmp_core::webhook_audit::WebhookOutcome::Rejected
        );
        assert_eq!(latest.status_code, 400);
        assert!(
            latest
                .detail
                .as_deref()
                .unwrap_or_default()
                .contains("disabled")
        );
        assert_eq!(latest.payload, r#"{"ping":true}"#);

        // 3. GET without crc_token is rejected and recorded.
        let bad_crc_resp = client.get(&webhook_url).send().await.unwrap();
        assert_eq!(bad_crc_resp.status(), reqwest::StatusCode::BAD_REQUEST);
        let latest = app_handle.webhook_audit.snapshot().remove(0);
        assert_eq!(latest.method, "GET");
        assert_eq!(latest.platform, "x");
        assert_eq!(
            latest.outcome,
            rtmp_core::webhook_audit::WebhookOutcome::Rejected
        );
        assert_eq!(latest.status_code, 400);
        assert_eq!(latest.detail.as_deref(), Some("Missing crc_token"));

        // Enable X webhooks and configure secret.
        let mut x_config = app_handle.config.get().as_ref().clone();
        x_config.chat.x_webhook_enabled = true;
        x_config.chat.x_api_secret = Some("audit-secret".into());
        app_handle
            .config
            .import(&serde_json::to_vec(&x_config).unwrap())
            .await
            .unwrap();

        // 4. Valid GET CRC challenge is accepted and recorded.
        let ok_crc_resp = client
            .get(format!("{webhook_url}?crc_token=challenge-123"))
            .send()
            .await
            .unwrap();
        assert_eq!(ok_crc_resp.status(), reqwest::StatusCode::OK);
        let latest = app_handle.webhook_audit.snapshot().remove(0);
        assert_eq!(latest.method, "GET");
        assert_eq!(latest.platform, "x");
        assert_eq!(
            latest.outcome,
            rtmp_core::webhook_audit::WebhookOutcome::Accepted
        );
        assert_eq!(latest.status_code, 200);
        assert_eq!(latest.detail.as_deref(), Some("CRC challenge verified"));

        // 5. Valid X chat event is accepted and recorded, and duplicate delivery is also recorded.
        let chat_body = r#"{"data":{"event_uuid":"evt-chat-1","event_type":"broadcast.chat","payload":{"message_id":"msg-1","message":"hello audit","author":{"data":{"id":"u1","username":"Tester"}}}}}"#;
        let chat_sig = rtmp_core::chat::x::response_token(chat_body, "audit-secret").unwrap();
        let first_chat = client
            .post(&webhook_url)
            .header("Content-Type", "application/json")
            .header("x-twitter-webhooks-signature", &chat_sig)
            .body(chat_body)
            .send()
            .await
            .unwrap();
        assert_eq!(first_chat.status(), reqwest::StatusCode::OK);
        let latest = app_handle.webhook_audit.snapshot().remove(0);
        assert_eq!(
            latest.outcome,
            rtmp_core::webhook_audit::WebhookOutcome::Accepted
        );
        assert_eq!(latest.detail.as_deref(), Some("Chat message queued"));

        let dup_chat = client
            .post(&webhook_url)
            .header("Content-Type", "application/json")
            .header("x-twitter-webhooks-signature", &chat_sig)
            .body(chat_body)
            .send()
            .await
            .unwrap();
        assert_eq!(dup_chat.status(), reqwest::StatusCode::OK);
        let latest = app_handle.webhook_audit.snapshot().remove(0);
        assert_eq!(
            latest.outcome,
            rtmp_core::webhook_audit::WebhookOutcome::Duplicate
        );
        assert_eq!(latest.status_code, 200);
        assert_eq!(latest.detail.as_deref(), Some("Duplicate event"));

        // 6. Unsupported HTTP method (PUT) is still recorded.
        let put_resp = client
            .put(&webhook_url)
            .body("ignored")
            .send()
            .await
            .unwrap();
        assert_eq!(put_resp.status(), reqwest::StatusCode::METHOD_NOT_ALLOWED);
        let latest = app_handle.webhook_audit.snapshot().remove(0);
        assert_eq!(latest.method, "PUT");
        assert_eq!(
            latest.outcome,
            rtmp_core::webhook_audit::WebhookOutcome::Rejected
        );
        assert_eq!(latest.status_code, 405);

        // 7. Oversized POST (> 128 KiB) rejected by BodyLimit is still recorded.
        let oversized = vec![b'a'; MAX_WEBHOOK_SIZE + 1];
        let oversized_resp = client
            .post(&webhook_url)
            .header("Content-Type", "application/octet-stream")
            .body(oversized)
            .send()
            .await
            .unwrap();
        assert_eq!(
            oversized_resp.status(),
            reqwest::StatusCode::PAYLOAD_TOO_LARGE
        );
        let latest = app_handle.webhook_audit.snapshot().remove(0);
        assert_eq!(latest.method, "POST");
        assert_eq!(
            latest.outcome,
            rtmp_core::webhook_audit::WebhookOutcome::Rejected
        );
        assert_eq!(latest.status_code, 413);
        assert_eq!(
            latest.detail.as_deref(),
            Some("Webhook body exceeds 128 KiB")
        );

        // 8. Logs page renders the audit entries with status badges and details.
        let logs_html = client
            .get(format!("http://{local_addr}/logs"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(logs_html.contains("400 Rejected"));
        assert!(logs_html.contains("200 Duplicate"));
        assert!(logs_html.contains("200 Accepted"));
        assert!(logs_html.contains("Webhook signature is missing"));
        assert!(logs_html.contains("CRC challenge verified"));

        server_task.abort();
        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[tokio::test]
    async fn overlay_events_http_sse_supports_incremental_append_and_last_event_id_resync() {
        let temp_dir = std::env::temp_dir().join(format!(
            "rtmp-overlay-http-sse-{}-{}",
            std::process::id(),
            TEST_PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let db_path = temp_dir.join("config.sqlite3");
        let (config_handle, _initial) = rtmp_core::config::ConfigHandle::open(&db_path)
            .await
            .unwrap();
        let metrics = Arc::new(rtmp_core::metrics::Metrics::default());
        let http_client = reqwest::Client::new();
        let app_handle = AppHandle::new(metrics, config_handle, http_client.clone(), 0)
            .await
            .unwrap();
        let mut overlay_config = app_handle.config.get().as_ref().clone();
        overlay_config.chat.queue_mode = false;
        overlay_config.chat.queue_capacity = 50;
        overlay_config.web_auth.overlay_token = "overlay-sse-token".into();
        app_handle
            .config
            .import(&serde_json::to_vec(&overlay_config).unwrap())
            .await
            .unwrap();
        app_handle.apply_chat_config().await.unwrap();
        app_handle
            .chat
            .enqueue(rtmp_core::chat::IncomingChatMessage {
                source: rtmp_core::chat::Source::Twitch,
                external_id: "seed-1".into(),
                author: "SeedUser".into(),
                user_id: Some("seed-user-1".into()),
                text: "Initial message".into(),
                parts: Vec::new(),
                avatar_url: None,
                sent_at: None,
            })
            .await
            .unwrap();

        let app = Router::builder()
            .discover()
            .assets(test_asset_bundle())
            .with(app_handle.clone())
            .layer(topcoat::runtime::RuntimeLayer::new())
            .build();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = topcoat::serve(listener, app).await;
        });

        let overlay_html = http_client
            .get(format!(
                "http://{local_addr}/overlay/chat?key=overlay-sse-token&theme=solid&limit=10"
            ))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let initial_rev = app_handle.chat.overlay_revision();
        assert!(overlay_html.contains(&format!("data-overlay-revision=\"{initial_rev}\"")));
        assert!(overlay_html.contains("Initial message"));

        // Connect caught-up SSE client with `?since=initial_rev`.
        let mut sse_response = http_client
            .get(format!(
                "http://{local_addr}/api/overlay/events?key=overlay-sse-token&since={initial_rev}"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(sse_response.status(), reqwest::StatusCode::OK);

        // Append a new message while connected.
        app_handle
            .chat
            .enqueue(rtmp_core::chat::IncomingChatMessage {
                source: rtmp_core::chat::Source::YouTube,
                external_id: "live-1".into(),
                author: "LiveUser".into(),
                user_id: Some("live-user-1".into()),
                text: "Live incremental message".into(),
                parts: Vec::new(),
                avatar_url: None,
                sent_at: None,
            })
            .await
            .unwrap();

        let mut received = String::new();
        while !received.contains("Live incremental message") {
            let chunk = tokio::time::timeout(Duration::from_secs(5), sse_response.chunk())
                .await
                .expect("timed out waiting for SSE chunk")
                .unwrap()
                .expect("SSE stream ended");
            received.push_str(&String::from_utf8_lossy(&chunk));
        }
        assert!(received.contains("event: chat_append"));
        assert!(received.contains(&format!("id: {}", initial_rev + 1)));
        assert!(!received.contains("Initial message"));

        // Reconnect using `Last-Event-ID: initial_rev` and verify missed append is replayed.
        let mut replay_response = http_client
            .get(format!(
                "http://{local_addr}/api/overlay/events?key=overlay-sse-token"
            ))
            .header("Last-Event-ID", initial_rev.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(replay_response.status(), reqwest::StatusCode::OK);
        let mut replayed = String::new();
        while !replayed.contains("Live incremental message") {
            let chunk = tokio::time::timeout(Duration::from_secs(5), replay_response.chunk())
                .await
                .expect("timed out waiting for replayed SSE chunk")
                .unwrap()
                .expect("replayed SSE stream ended");
            replayed.push_str(&String::from_utf8_lossy(&chunk));
        }
        assert!(replayed.contains("event: chat_append"));
        assert!(replayed.contains(&format!("id: {}", initial_rev + 1)));

        server_task.abort();
        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[tokio::test]
    async fn alert_media_conditional_requests_cover_tags_lists_wildcards_uploads_imports_and_deletion()
     {
        use base64::{Engine, engine::general_purpose::STANDARD};
        use rtmp_core::chat::automations::alerts;

        let temp_dir = std::env::temp_dir().join(format!(
            "rtmp-alert-media-conditional-{}-{}",
            std::process::id(),
            TEST_PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::create_dir_all(&temp_dir);
        let config_path = temp_dir.join("config.sqlite3");
        let client = reqwest::Client::new();
        let (config_handle, _config) = rtmp_core::config::ConfigHandle::open(&config_path)
            .await
            .unwrap();
        let metrics = Arc::new(rtmp_core::metrics::Metrics::default());
        let app_handle = AppHandle::new(metrics, config_handle, client.clone(), 1935)
            .await
            .unwrap();

        let app = Router::builder()
            .discover()
            .assets(test_asset_bundle())
            .with(app_handle.clone())
            .layer(topcoat::runtime::RuntimeLayer::new())
            .build();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = topcoat::serve(listener, app).await;
        });

        let media_url = |name: &str| format!("http://{local_addr}/api/alerts/media?name={name}");

        // Missing asset returns 404 for unconditional, tagged, and wildcard requests.
        assert_eq!(
            client
                .get(media_url("missing.gif"))
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::NOT_FOUND
        );
        assert_eq!(
            client
                .get(media_url("missing.gif"))
                .header(reqwest::header::IF_NONE_MATCH, "*")
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::NOT_FOUND
        );
        assert_eq!(
            client
                .get(media_url("missing.gif"))
                .header(reqwest::header::IF_NONE_MATCH, "\"deadbeef\"")
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::NOT_FOUND
        );

        // Upload v1 and verify initial 200 response headers & body.
        let v1_bytes = b"GIF89aversion-one-payload";
        alerts::upload(app_handle.config.database(), "cheer.gif".into(), v1_bytes)
            .await
            .unwrap();

        let resp = client.get(media_url("cheer.gif")).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert_eq!(resp.headers()["content-type"], "image/gif");
        assert_eq!(resp.headers()["cache-control"], "private, no-cache");
        assert_eq!(resp.headers()["x-content-type-options"], "nosniff");
        let etag_v1 = resp.headers()["etag"].to_str().unwrap().to_owned();
        assert_eq!(resp.bytes().await.unwrap().as_ref(), v1_bytes);

        // Exact strong tag match -> 304 Not Modified.
        let resp = client
            .get(media_url("cheer.gif"))
            .header(reqwest::header::IF_NONE_MATCH, &etag_v1)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::NOT_MODIFIED);
        assert_eq!(resp.headers()["etag"], etag_v1.as_str());
        assert_eq!(resp.headers()["cache-control"], "private, no-cache");
        assert!(resp.bytes().await.unwrap().is_empty());

        // Weak tag match -> 304 Not Modified.
        let weak_v1 = format!("W/{etag_v1}");
        let resp = client
            .get(media_url("cheer.gif"))
            .header(reqwest::header::IF_NONE_MATCH, &weak_v1)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::NOT_MODIFIED);
        assert_eq!(resp.headers()["etag"], etag_v1.as_str());

        // Tag lists (with quoted commas and weak tags) -> 304 Not Modified.
        let tag_list = format!("\"other,tag\", W/{etag_v1}, \"third\"");
        let resp = client
            .get(media_url("cheer.gif"))
            .header(reqwest::header::IF_NONE_MATCH, &tag_list)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::NOT_MODIFIED);

        // Multiple If-None-Match headers -> 304 Not Modified when any matches.
        let resp = client
            .get(media_url("cheer.gif"))
            .header(reqwest::header::IF_NONE_MATCH, "\"stale\"")
            .header(reqwest::header::IF_NONE_MATCH, &etag_v1)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::NOT_MODIFIED);

        // Non-matching tag list -> 200 OK with body and current ETag.
        let resp = client
            .get(media_url("cheer.gif"))
            .header(reqwest::header::IF_NONE_MATCH, "\"stale\", W/\"older\"")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert_eq!(resp.headers()["etag"], etag_v1.as_str());
        assert_eq!(resp.bytes().await.unwrap().as_ref(), v1_bytes);

        // Wildcard -> 304 Not Modified for existing asset.
        let resp = client
            .get(media_url("cheer.gif"))
            .header(reqwest::header::IF_NONE_MATCH, "*")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::NOT_MODIFIED);
        assert_eq!(resp.headers()["etag"], etag_v1.as_str());

        // Replacement via delete + upload: old validator gets 200 with new bytes and new ETag.
        let v2_bytes = b"GIF89aversion-two-payload";
        alerts::delete(app_handle.config.database(), "cheer.gif")
            .await
            .unwrap();
        alerts::upload(app_handle.config.database(), "cheer.gif".into(), v2_bytes)
            .await
            .unwrap();

        let resp = client
            .get(media_url("cheer.gif"))
            .header(reqwest::header::IF_NONE_MATCH, &etag_v1)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let etag_v2 = resp.headers()["etag"].to_str().unwrap().to_owned();
        assert_ne!(etag_v2, etag_v1);
        assert_eq!(resp.bytes().await.unwrap().as_ref(), v2_bytes);

        // Replacement via config import updates validator; old validator gets imported bytes.
        let exported_bytes = client
            .get(format!("http://{local_addr}/api/config"))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let mut bundle: rtmp_core::config::ConfigExport =
            serde_json::from_slice(&exported_bytes).unwrap();
        let v3_bytes = b"GIF89aversion-three-imported";
        bundle.media = vec![alerts::ExportedMedia {
            name: "cheer.gif".into(),
            content_type: "image/gif".into(),
            data: STANDARD.encode(v3_bytes),
            allow_repeats: true,
        }];
        let import_resp = client
            .post(format!("http://{local_addr}/api/config/import"))
            .header("Content-Type", "application/json")
            .body(serde_json::to_vec(&bundle).unwrap())
            .send()
            .await
            .unwrap();
        assert_eq!(import_resp.status(), reqwest::StatusCode::NO_CONTENT);

        let resp = client
            .get(media_url("cheer.gif"))
            .header(reqwest::header::IF_NONE_MATCH, &etag_v2)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let etag_v3 = resp.headers()["etag"].to_str().unwrap().to_owned();
        assert_ne!(etag_v3, etag_v2);
        assert_eq!(resp.bytes().await.unwrap().as_ref(), v3_bytes);

        let resp = client
            .get(media_url("cheer.gif"))
            .header(reqwest::header::IF_NONE_MATCH, &etag_v3)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::NOT_MODIFIED);

        // Deletion invalidates both specific ETag and wildcard.
        alerts::delete(app_handle.config.database(), "cheer.gif")
            .await
            .unwrap();
        assert_eq!(
            client
                .get(media_url("cheer.gif"))
                .header(reqwest::header::IF_NONE_MATCH, &etag_v3)
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::NOT_FOUND
        );
        assert_eq!(
            client
                .get(media_url("cheer.gif"))
                .header(reqwest::header::IF_NONE_MATCH, "*")
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::NOT_FOUND
        );

        server_task.abort();
        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[tokio::test]
    async fn alert_media_200_response_pairs_validator_with_bytes_during_concurrent_replacement() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        use rtmp_core::chat::automations::alerts;

        let temp_dir = std::env::temp_dir().join(format!(
            "rtmp-alert-media-race-{}-{}",
            std::process::id(),
            TEST_PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::create_dir_all(&temp_dir);
        let config_path = temp_dir.join("config.sqlite3");
        let client = reqwest::Client::new();
        let (config_handle, _config) = rtmp_core::config::ConfigHandle::open(&config_path)
            .await
            .unwrap();
        let metrics = Arc::new(rtmp_core::metrics::Metrics::default());
        let app_handle = AppHandle::new(metrics, config_handle, client.clone(), 1935)
            .await
            .unwrap();

        let app = Router::builder()
            .discover()
            .assets(test_asset_bundle())
            .with(app_handle.clone())
            .layer(topcoat::runtime::RuntimeLayer::new())
            .build();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = topcoat::serve(listener, app).await;
        });

        let initial_bytes = b"GIF89ainitial-body";
        alerts::upload(
            app_handle.config.database(),
            "swap.gif".into(),
            initial_bytes,
        )
        .await
        .unwrap();

        let db = app_handle.config.database().clone();
        let writer = tokio::spawn(async move {
            for round in 0u32..24 {
                let payload = format!("GIF89areplacement-round-{round}");
                let imported = alerts::validate_import(vec![alerts::ExportedMedia {
                    name: "swap.gif".into(),
                    content_type: "image/gif".into(),
                    data: STANDARD.encode(payload.as_bytes()),
                    allow_repeats: true,
                }])
                .await
                .unwrap();
                alerts::replace_all_validated(&db, imported).await.unwrap();
            }
        });

        let url = format!("http://{local_addr}/api/alerts/media?name=swap.gif");
        let mut last_etag = "\"stale-validator\"".to_owned();
        for _ in 0..48 {
            let resp = client
                .get(&url)
                .header(reqwest::header::IF_NONE_MATCH, &last_etag)
                .send()
                .await
                .unwrap();
            if resp.status() == reqwest::StatusCode::OK {
                let etag = resp.headers()["etag"].to_str().unwrap().to_owned();
                let content_type = resp.headers()["content-type"].to_str().unwrap().to_owned();
                let body = resp.bytes().await.unwrap();
                let expected_etag = alerts::compute_etag(&content_type, &STANDARD.encode(&body));
                assert_eq!(
                    etag, expected_etag,
                    "200 response paired mismatched ETag with body bytes"
                );
                last_etag = etag;
            } else {
                assert_eq!(resp.status(), reqwest::StatusCode::NOT_MODIFIED);
            }
        }

        writer.await.unwrap();
        server_task.abort();
        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[tokio::test]
    async fn events_page_does_not_query_or_embed_automation_memory_while_closed() {
        let temp_dir = std::env::temp_dir().join(format!(
            "rtmp-events-memory-lazy-{}-{}",
            std::process::id(),
            TEST_PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::create_dir_all(&temp_dir);
        let config_path = temp_dir.join("config.sqlite3");
        let client = reqwest::Client::new();
        let (config_handle, _config) = rtmp_core::config::ConfigHandle::open(&config_path)
            .await
            .unwrap();
        let metrics = Arc::new(rtmp_core::metrics::Metrics::default());
        let app_handle = AppHandle::new(metrics, config_handle, client.clone(), 1935)
            .await
            .unwrap();

        app_handle
            .chat
            .save_automation(
                None,
                rtmp_core::chat::automations::AutomationDefinition {
                    name: "Lazy Rule".to_owned(),
                    trigger: rtmp_core::chat::automations::AutomationTrigger::Internal,
                    pattern: "type == 'lazy.seed'".to_owned(),
                    script: "state.secret_marker = event.marker;".to_owned(),
                    enabled: true,
                    consume: false,
                },
            )
            .await
            .unwrap();
        assert!(
            app_handle
                .chat
                .process_internal_event(rtmp_core::chat::automations::InternalEvent::new(
                    "lazy.seed",
                    "lazy-seed-1",
                    serde_json::json!({ "marker": "lazy-memory-sentinel" }),
                ))
                .await
                .unwrap()
        );
        assert_eq!(app_handle.chat.automation_memory_queries(), 0);

        let app = Router::builder()
            .discover()
            .assets(test_asset_bundle())
            .with(app_handle.clone())
            .layer(topcoat::runtime::RuntimeLayer::new())
            .build();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = topcoat::serve(listener, app).await;
        });

        let response = client
            .get(format!("http://{local_addr}/events"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let html = response.text().await.unwrap();
        assert!(html.contains(">Memory</button>"));
        assert!(
            !html.contains("lazy-memory-sentinel"),
            "collapsed memory panel must not render stored memory on initial page load"
        );
        assert_eq!(
            app_handle.chat.automation_memory_queries(),
            0,
            "initial /events load must not query automation memory while the panel is collapsed"
        );

        server_task.abort();
        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[test]
    fn oauth_redirect_uri_infers_origin_from_request_headers_when_unset() {
        let mut server = rtmp_core::config::ServerSettings::default();
        let mut headers = topcoat::router::HeaderMap::new();
        headers.insert(
            topcoat::router::header::HOST,
            "stream.example.com".parse().unwrap(),
        );
        headers.insert("x-forwarded-proto", "https".parse().unwrap());
        assert_eq!(
            oauth_redirect_uri_for_headers(&headers, &server),
            "https://stream.example.com/api/oauth/callback"
        );

        // X-Forwarded-Host takes precedence over Host.
        headers.insert("x-forwarded-host", "public.example.com".parse().unwrap());
        assert_eq!(
            oauth_redirect_uri_for_headers(&headers, &server),
            "https://public.example.com/api/oauth/callback"
        );

        // Explicit public_base_url always overrides request headers.
        server.public_base_url = Some("https://override.example.com/".into());
        assert_eq!(
            oauth_redirect_uri_for_headers(&headers, &server),
            "https://override.example.com/api/oauth/callback"
        );

        // Missing headers fall back to localhost:<api_listen.port()>.
        server.public_base_url = None;
        let empty = topcoat::router::HeaderMap::new();
        assert_eq!(
            oauth_redirect_uri_for_headers(&empty, &server),
            "http://localhost:3000/api/oauth/callback"
        );
    }

    #[tokio::test]
    async fn targets_page_renders_multiple_connected_category_targets_without_panicking() {
        let temp_dir = std::env::temp_dir().join(format!(
            "rtmp-stream-info-test-{}-{}",
            std::process::id(),
            TEST_PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let (config, _) = rtmp_core::config::ConfigHandle::open(&temp_dir.join("config.sqlite3"))
            .await
            .unwrap();
        config
            .add_target(rtmp_core::config::TargetPlatformKind::Twitch)
            .await
            .unwrap();
        let (updated, _, _) = config
            .add_target(rtmp_core::config::TargetPlatformKind::Twitch)
            .await
            .unwrap();
        assert_eq!(updated.targets.len(), 2);

        let app = AppHandle::new(Arc::default(), config, reqwest::Client::new(), 1935)
            .await
            .unwrap();
        let tokens = rtmp_core::oauth::TokenSet {
            access_token: "test-access".to_string(),
            refresh_token: Some("test-refresh".to_string()),
            expires_at: i64::MAX,
            scopes: "channel:manage:broadcast".to_string(),
        };
        for target in &updated.targets {
            app.oauth
                .save_token(
                    &target.id,
                    rtmp_core::config::TargetPlatformKind::Twitch,
                    &tokens,
                    &rtmp_core::oauth::OAuthAccount {
                        account_id: target.id.clone(),
                        account_name: target.name.clone(),
                    },
                )
                .await
                .unwrap();
        }

        let router = Router::builder()
            .discover()
            .assets(test_asset_bundle())
            .with(app)
            .layer(topcoat::runtime::RuntimeLayer::new())
            .build();

        let response = router
            .handle(
                topcoat::router::request::Request::builder()
                    .uri("/targets")
                    .body(topcoat::router::Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(response.status(), topcoat::router::StatusCode::OK);
        let body = topcoat::router::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = std::str::from_utf8(&body).unwrap();
        for target in &updated.targets {
            assert!(html.contains(&format!("{} Category", target.name)));
        }

        let _ = std::fs::remove_dir_all(temp_dir);
    }
}
