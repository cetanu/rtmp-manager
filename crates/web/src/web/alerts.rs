//! Alert overlay transport and authenticated media management.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use rtmp_core::chat::automations::alerts;
use topcoat::context::Cx;
use topcoat::view::ViewExt;

pub(crate) const SCRIPT: Asset = asset!("static/alerts.js");

#[page("/overlay/alerts")]
async fn alert_overlay(cx: &Cx) -> Result<impl View> {
    Ok(view! {
        <!DOCTYPE html>
        <html lang="en">
            <head>
                <meta charset="UTF-8" />
                <title>"RTMP Manager Alerts Overlay"</title>
                app_styles()
                <script src=(SCRIPT) defer="defer"></script>
            </head>
            <body
                style="margin:0;background:transparent;overflow:hidden"
                data-alert-overlay=""
            >
                <div
                    id="alert-stage"
                    class="font-sans text-4xl leading-tight font-bold"
                    style="position:relative;width:100vw;height:100vh;color:white;text-align:center;text-shadow:0 2px 6px black"
                ></div>
            </body>
        </html>
    })
}

#[route(GET "/api/alerts/events")]
async fn alert_events(
    cx: &Cx,
) -> Result<Sse<impl futures_util::Stream<Item = Result<SseEvent>> + use<>>> {
    let app: &AppHandle = context(cx);
    app.telemetry.record_alerts_overlay_connected();
    // A new connection starts with future alerts only; reconnecting never replays old sounds.
    let receiver = app.chat.subscribe_alerts();
    let stream = futures_util::stream::unfold(receiver, |mut receiver| async move {
        loop {
            match receiver.recv().await {
                Ok(alert) => {
                    return Some((SseEvent::new().event("alert").json_data(&alert), receiver));
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    Ok(Sse::new(stream).keep_alive(KeepAlive::new()))
}

#[derive(Deserialize)]
struct MediaQuery {
    name: String,
}

#[derive(Deserialize)]
struct RepeatQuery {
    name: String,
    allow: bool,
}

#[route(POST "/api/alerts/media/repeats")]
async fn set_media_repeats(cx: &Cx) -> Result<Response> {
    let query: RepeatQuery = parse_query_params(cx)?;
    let app: &AppHandle = context(cx);
    alerts::set_allow_repeats(app.config.database(), &query.name, query.allow)
        .await
        .map_err(|e| bad_request(e.to_string()))?;
    media_library_response(cx).await
}

fn if_none_match_matches(req_headers: &topcoat::router::HeaderMap, etag: &str) -> bool {
    req_headers
        .get_all(topcoat::router::header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|header| header_matches_etag(header, etag))
}

fn header_matches_etag(header: &str, etag: &str) -> bool {
    let trimmed = header.trim();
    if trimmed == "*" {
        return true;
    }
    enum ScanState {
        Unquoted,
        InQuotes,
        InQuotesEscaped,
    }
    let mut state = ScanState::Unquoted;
    let mut start = 0;
    for (idx, ch) in trimmed.char_indices() {
        state = match (state, ch) {
            (ScanState::InQuotesEscaped, _) => ScanState::InQuotes,
            (ScanState::InQuotes, '\\') => ScanState::InQuotesEscaped,
            (ScanState::InQuotes, '"') => ScanState::Unquoted,
            (ScanState::InQuotes, _) => ScanState::InQuotes,
            (ScanState::Unquoted, '"') => ScanState::InQuotes,
            (ScanState::Unquoted, ',') => {
                if tag_matches_etag(&trimmed[start..idx], etag) {
                    return true;
                }
                start = idx + 1;
                ScanState::Unquoted
            }
            (ScanState::Unquoted, _) => ScanState::Unquoted,
        };
    }
    tag_matches_etag(&trimmed[start..], etag)
}

fn tag_matches_etag(raw_tag: &str, etag: &str) -> bool {
    let tag = raw_tag.trim();
    tag == "*" || tag == etag || tag.strip_prefix("W/") == Some(etag)
}

fn not_modified_response(etag: &str) -> Result<Response> {
    let mut response = Response::new(topcoat::router::Body::empty());
    *response.status_mut() = topcoat::router::StatusCode::NOT_MODIFIED;
    response
        .headers_mut()
        .insert(topcoat::router::header::ETAG, etag.parse()?);
    response.headers_mut().insert(
        topcoat::router::header::CACHE_CONTROL,
        "private, no-cache".parse()?,
    );
    Ok(response)
}

#[route(
    GET "/api/alerts/media",
    with(topcoat::router::BodyLimit::max(
        rtmp_core::chat::automations::alerts::MAX_MEDIA_BYTES + 64 * 1024,
    ))
)]
async fn serve_alert_media(cx: &Cx) -> Result<Response> {
    let query: MediaQuery = parse_query_params(cx)?;
    let app: &AppHandle = context(cx);
    let db = app.config.database();
    let req_headers = headers(cx);
    let has_if_none_match = req_headers
        .get(topcoat::router::header::IF_NONE_MATCH)
        .is_some();

    if has_if_none_match {
        let metadata_etag = alerts::get_etag(db, &query.name)
            .await
            .map_err(|_| not_found())?;
        if let Some(etag) = metadata_etag
            && if_none_match_matches(req_headers, &etag)
        {
            return not_modified_response(&etag);
        }
    }

    let media = alerts::get(db, &query.name)
        .await
        .map_err(|_| not_found())?;
    let etag = alerts::resolve_etag(db, &media).await;
    if has_if_none_match && if_none_match_matches(req_headers, &etag) {
        return not_modified_response(&etag);
    }

    let bytes = STANDARD
        .decode(&media.data)
        .map_err(internal_server_error)?;
    let mut response = Response::new(topcoat::router::Body::from(bytes));
    response.headers_mut().insert(
        topcoat::router::header::CONTENT_TYPE,
        media.content_type.parse()?,
    );
    response
        .headers_mut()
        .insert(topcoat::router::header::ETAG, etag.parse()?);
    response.headers_mut().insert(
        topcoat::router::header::CACHE_CONTROL,
        "private, no-cache".parse()?,
    );
    response.headers_mut().insert(
        topcoat::router::header::X_CONTENT_TYPE_OPTIONS,
        "nosniff".parse()?,
    );
    Ok(response)
}

#[route(
    POST "/api/alerts/media",
    with(topcoat::router::BodyLimit::max(
        rtmp_core::chat::automations::alerts::MAX_MEDIA_BYTES + 64 * 1024,
    ))
)]
async fn upload_alert_media(cx: &Cx, mut multipart: Multipart) -> Result<Response> {
    let app: &AppHandle = context(cx);
    while let Some(field) = multipart.next_field().await? {
        if field.name() != Some("media") {
            continue;
        }
        let name = field.file_name().unwrap_or_default().to_owned();
        let bytes = field.bytes().await?;
        alerts::upload(app.config.database(), name, &bytes)
            .await
            .map_err(|e| bad_request(e.to_string()))?;
        return media_library_response(cx).await;
    }
    Err(bad_request("Select a media file").into())
}

#[route(POST "/api/alerts/media/delete")]
async fn delete_alert_media(cx: &Cx) -> Result<Response> {
    let query: MediaQuery = parse_query_params(cx)?;
    let app: &AppHandle = context(cx);
    alerts::delete(app.config.database(), &query.name)
        .await
        .map_err(|e| bad_request(e.to_string()))?;
    media_library_response(cx).await
}

async fn media_library_response(cx: &Cx) -> Result<Response> {
    let __cx = cx;
    let fragment = view! { crate::web::components::automation_media::automation_media() };
    topcoat::router::content::Html(fragment.single().await?.render(cx)).into_response(cx)
}
