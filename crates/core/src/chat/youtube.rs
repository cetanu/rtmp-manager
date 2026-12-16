use crate::chat::types::{
    ChatMessagePart, EnqueueOutcome, IncomingChatMessage, Source, YouTubeChatConfig,
    YouTubeChatSink, YouTubeChatTarget, YouTubeIngestState,
};
use crate::chat::youtube_grpc::{self, StreamListExit};
use crate::config::validate_outbound_url;
use crate::server::preview::{StreamState, StreamStatus};
use crate::util::now_unix_ms;
use anyhow::{Context, Result, bail};
use regex::Regex;
use reqwest::Client;
use reqwest::header::{ACCEPT_LANGUAGE, USER_AGENT};
use std::sync::LazyLock;
use std::time::Duration;
use tokio::sync::watch;

const DEFAULT_INNERTUBE_API_KEY: &str = "AIzaSyAO_FJ2SlqU8Q4STEHLGCilw_Y9_11qcW8";
const INNERTUBE_LIVE_CHAT_URL: &str = "https://www.youtube.com/youtubei/v1/live_chat/get_live_chat";
const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";
const BROWSER_ACCEPT_LANGUAGE: &str = "en-US,en;q=0.9";

const API_KEY_PATTERN: &str = r#""INNERTUBE_API_KEY":"([^"]+)""#;
const INITIAL_DATA_PATTERN: &str =
    r#"(?:window\["ytInitialData"\]|var ytInitialData)\s*=\s*(\{.+?\});</script>"#;
const CANONICAL_URL_PATTERN: &str = r#"<link rel="canonical" href="([^"]+)""#;
const VIDEO_ID_PATTERN: &str = r#""videoId":"([a-zA-Z0-9_-]{11})""#;
const WATCH_URL_PATTERN: &str = r#"[?&]v=([a-zA-Z0-9_-]{11})"#;
const SHORT_URL_PATTERN: &str = r#"youtu\.be/([a-zA-Z0-9_-]{11})"#;

const CHANNEL_ID_LENGTH: usize = 24;
const VIDEO_ID_LENGTH: usize = 11;
static WATCH_URL_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(WATCH_URL_PATTERN).expect("valid watch URL regex"));
static SHORT_URL_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(SHORT_URL_PATTERN).expect("valid short URL regex"));
const CHANNEL_RESOLUTION_INITIAL_DELAY: Duration = Duration::from_secs(30);
const CHANNEL_RESOLUTION_MAX_DELAY: Duration = Duration::from_secs(300);
const DIRECT_RESOLUTION_INITIAL_DELAY: Duration = Duration::from_secs(5);
const DIRECT_RESOLUTION_MAX_DELAY: Duration = Duration::from_secs(60);
const POLL_TIMEOUT_MIN_MS: u64 = 1_000;
const POLL_TIMEOUT_MAX_MS: u64 = 60_000;
const INNERTUBE_CLIENT_VERSION: &str = "2.20240101.00.00";

#[derive(Debug, Clone)]
struct LiveChatSession {
    api_key: String,
    continuation_token: String,
    video_id: String,
}

pub async fn run<S: YouTubeChatSink>(client: Client, chat: S, mut config: YouTubeChatConfig) {
    let Some(mut stream_status) = config.stream_status.take() else {
        run_live_session(&client, &chat, &config).await;
        return;
    };

    loop {
        if stream_status.borrow().state != StreamState::Live {
            chat.update_youtube_status(
                YouTubeIngestState::Off,
                "Waiting for stream to go live.".to_string(),
                None,
                None,
            );
            if !wait_for_stream_state(&mut stream_status, true).await {
                return;
            }
        }

        tracing::info!("Stream is live; activating YouTube live chat ingest");
        tokio::select! {
            _ = run_live_session(&client, &chat, &config) => {}
            still_open = wait_for_stream_state(&mut stream_status, false) => {
                tracing::info!("Stream is no longer live; pausing YouTube live chat ingest");
                if !still_open {
                    return;
                }
            }
        }
    }
}

async fn wait_for_stream_state(
    stream_status: &mut watch::Receiver<StreamStatus>,
    want_live: bool,
) -> bool {
    loop {
        let is_live = stream_status.borrow().state == StreamState::Live;
        if is_live == want_live {
            return true;
        }
        if stream_status.changed().await.is_err() {
            return false;
        }
    }
}

async fn run_live_session<S: YouTubeChatSink>(
    client: &Client,
    chat: &S,
    config: &YouTubeChatConfig,
) {
    if let Some(oauth_cfg) = &config.oauth {
        let StreamListExit::FallbackToWeb(reason) =
            youtube_grpc::run_stream_list(client, chat, config, oauth_cfg).await;
        tracing::warn!("YouTube gRPC streamList falling back to web polling: {reason}");
        chat.update_youtube_status(
            YouTubeIngestState::Resolving,
            format!("Falling back to YouTube web polling ({reason})"),
            None,
            None,
        );
    }

    let session = resolve_session_with_retry(client, chat, &config.target).await;
    poll_live_chat(client, chat, config, session).await;
}

async fn resolve_session_with_retry(
    client: &Client,
    chat: &impl YouTubeChatSink,
    target: &YouTubeChatTarget,
) -> LiveChatSession {
    let (mut resolution_delay, maximum_resolution_delay) = match target {
        YouTubeChatTarget::Channel(_) => (
            CHANNEL_RESOLUTION_INITIAL_DELAY,
            CHANNEL_RESOLUTION_MAX_DELAY,
        ),
        YouTubeChatTarget::LiveChat(_) | YouTubeChatTarget::Video(_) => {
            (DIRECT_RESOLUTION_INITIAL_DELAY, DIRECT_RESOLUTION_MAX_DELAY)
        }
    };

    loop {
        chat.update_youtube_status(
            YouTubeIngestState::Resolving,
            "Resolving the active YouTube live chat via web UI".to_string(),
            None,
            None,
        );
        match resolve_live_chat_session(client, target).await {
            Ok(session) => {
                chat.update_youtube_status(
                    YouTubeIngestState::Connected,
                    format!(
                        "Connected to YouTube live chat for video {}",
                        session.video_id
                    ),
                    Some(now_unix_ms()),
                    None,
                );
                return session;
            }
            Err(error) => {
                let detail = format!(
                    "Could not resolve an active YouTube live stream: {error:#}. Retrying in {} seconds",
                    resolution_delay.as_secs()
                );
                tracing::warn!("{detail}");
                chat.update_youtube_status(YouTubeIngestState::Error, detail, None, None);
                tokio::time::sleep(resolution_delay).await;
                resolution_delay = (resolution_delay * 2).min(maximum_resolution_delay);
            }
        }
    }
}

async fn poll_live_chat(
    client: &Client,
    chat: &impl YouTubeChatSink,
    config: &YouTubeChatConfig,
    session: LiveChatSession,
) {
    enum WebPollState {
        Polling {
            session: LiveChatSession,
            retry_delay: Duration,
            idle_polls: u32,
        },
        ReResolving {
            delay: Duration,
        },
    }

    let mut state = WebPollState::Polling {
        session,
        retry_delay: Duration::from_secs(2),
        idle_polls: 0,
    };

    loop {
        match &mut state {
            WebPollState::Polling {
                session,
                retry_delay,
                idle_polls,
            } => match fetch_innertube_page(client, session).await {
                Ok(page) => {
                    *retry_delay = Duration::from_secs(2);
                    session.continuation_token = page.next_continuation_token;
                    let mut accepted = 0_u64;

                    for item in page.messages {
                        if item.text.trim().is_empty() {
                            continue;
                        }
                        match chat.enqueue(item).await {
                            Ok(EnqueueOutcome::Accepted) => accepted += 1,
                            Ok(EnqueueOutcome::Duplicate | EnqueueOutcome::Dropped) => {}
                            Err(error) => {
                                tracing::warn!("Discarding invalid YouTube chat message: {error}");
                            }
                        }
                    }

                    *idle_polls = if accepted == 0 {
                        idle_polls.saturating_add(1)
                    } else {
                        0
                    };

                    let api_interval = Duration::from_millis(
                        page.timeout_millis
                            .clamp(POLL_TIMEOUT_MIN_MS, POLL_TIMEOUT_MAX_MS),
                    );
                    let base_interval = api_interval.max(config.min_poll_interval);
                    let adaptive_delay = if config.adaptive_polling && *idle_polls >= 3 {
                        Duration::from_secs(u64::from((*idle_polls - 2).min(5)) * 2)
                    } else {
                        Duration::ZERO
                    };
                    let poll_interval = base_interval + adaptive_delay;
                    let detail = if accepted == 0 {
                        format!(
                            "Connected ({}); no new messages. Next poll in {:.1}s",
                            session.video_id,
                            poll_interval.as_secs_f32()
                        )
                    } else {
                        format!(
                            "Received {accepted} message(s) ({}); next poll in {:.1}s",
                            session.video_id,
                            poll_interval.as_secs_f32()
                        )
                    };
                    chat.update_youtube_status(
                        YouTubeIngestState::Polling,
                        detail,
                        Some(now_unix_ms()),
                        Some(accepted),
                    );
                    tokio::time::sleep(poll_interval).await;
                }
                Err(PollFailure::SessionExpired(reason)) => {
                    let detail = format!(
                        "YouTube live chat session ended or expired ({reason:#}). Re-resolving active stream..."
                    );
                    tracing::warn!("{detail}");
                    chat.update_youtube_status(YouTubeIngestState::Resolving, detail, None, None);
                    state = WebPollState::ReResolving {
                        delay: Duration::from_secs(5),
                    };
                }
                Err(PollFailure::Retry(error)) => {
                    let detail = format!(
                        "YouTube chat poll failed: {error:#}. Retrying in {} seconds",
                        retry_delay.as_secs()
                    );
                    tracing::warn!("{detail}");
                    chat.update_youtube_status(YouTubeIngestState::Error, detail, None, None);
                    tokio::time::sleep(*retry_delay).await;
                    *retry_delay = (*retry_delay * 2).min(Duration::from_secs(60));
                }
            },
            WebPollState::ReResolving { delay } => {
                tokio::time::sleep(*delay).await;
                match resolve_live_chat_session(client, &config.target).await {
                    Ok(new_session) => {
                        state = WebPollState::Polling {
                            session: new_session,
                            retry_delay: Duration::from_secs(2),
                            idle_polls: 0,
                        };
                    }
                    Err(error) => {
                        let next_delay = (*delay * 2).min(Duration::from_secs(60));
                        let err_detail = format!(
                            "Failed to re-resolve YouTube stream: {error:#}. Retrying in {}s",
                            next_delay.as_secs()
                        );
                        tracing::warn!("{err_detail}");
                        chat.update_youtube_status(
                            YouTubeIngestState::Error,
                            err_detail,
                            None,
                            None,
                        );
                        *delay = next_delay;
                    }
                }
            }
        }
    }
}

async fn resolve_live_chat_session(
    client: &Client,
    target: &YouTubeChatTarget,
) -> Result<LiveChatSession> {
    match target {
        YouTubeChatTarget::LiveChat(chat_id) => {
            if let Some(video_id) = extract_video_id(chat_id) {
                bootstrap_live_chat_session(client, &video_id).await
            } else {
                Ok(LiveChatSession {
                    api_key: DEFAULT_INNERTUBE_API_KEY.to_string(),
                    continuation_token: chat_id.clone(),
                    video_id: "live_chat".to_string(),
                })
            }
        }
        YouTubeChatTarget::Video(video_input) => {
            let video_id = extract_video_id(video_input)
                .ok_or_else(|| anyhow::anyhow!("Invalid YouTube video ID or URL: {video_input}"))?;
            bootstrap_live_chat_session(client, &video_id).await
        }
        YouTubeChatTarget::Channel(channel_input) => {
            let video_id = resolve_channel_live_video(client, channel_input).await?;
            bootstrap_live_chat_session(client, &video_id).await
        }
    }
}

pub(crate) fn validate_channel_input(channel_input: &str) -> Result<()> {
    let url = normalize_channel_url(channel_input)?;
    validate_outbound_url(&url, &["http", "https"], "YouTube channel URL")?;
    let parsed = reqwest::Url::parse(&url)?;
    if !matches!(
        parsed.host_str(),
        Some("youtube.com" | "www.youtube.com" | "m.youtube.com")
    ) {
        bail!("YouTube channel URL must use a YouTube host");
    }
    Ok(())
}

pub fn normalize_channel_url(channel_input: &str) -> Result<String> {
    let trimmed = channel_input.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        let parsed =
            reqwest::Url::parse(trimmed).context("YouTube channel input is not a valid URL")?;
        if !matches!(
            parsed.host_str(),
            Some("youtube.com" | "www.youtube.com" | "m.youtube.com")
        ) {
            bail!("YouTube channel URL must use a YouTube host");
        }
        if trimmed.ends_with("/live") {
            Ok(trimmed.to_string())
        } else {
            Ok(format!("{}/live", trimmed.trim_end_matches('/')))
        }
    } else if trimmed.starts_with('@') {
        Ok(format!("https://www.youtube.com/{trimmed}/live"))
    } else if trimmed.starts_with("UC") && trimmed.len() == CHANNEL_ID_LENGTH {
        Ok(format!("https://www.youtube.com/channel/{trimmed}/live"))
    } else {
        Ok(format!("https://www.youtube.com/@{trimmed}/live"))
    }
}

pub fn extract_video_id(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if let Some(captures) = WATCH_URL_REGEX.captures(trimmed) {
        return captures.get(1).map(|m| m.as_str().to_string());
    }
    if let Some(captures) = SHORT_URL_REGEX.captures(trimmed) {
        return captures.get(1).map(|m| m.as_str().to_string());
    }
    if trimmed.len() == VIDEO_ID_LENGTH
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Some(trimmed.to_string());
    }
    None
}

async fn resolve_channel_live_video(client: &Client, channel_input: &str) -> Result<String> {
    let url = normalize_channel_url(channel_input)?;
    validate_channel_input(channel_input)?;
    let response = client
        .get(&url)
        .header(USER_AGENT, BROWSER_USER_AGENT)
        .header(ACCEPT_LANGUAGE, BROWSER_ACCEPT_LANGUAGE)
        .send()
        .await
        .with_context(|| format!("Failed to request YouTube live URL: {url}"))?;

    let final_url = response.url().as_str().to_string();
    let body = response
        .text()
        .await
        .context("Failed to read YouTube channel response body")?;

    if let Some(captures) = Regex::new(WATCH_URL_PATTERN)?.captures(&final_url) {
        return Ok(captures[1].to_string());
    }

    if let Some(captures) = Regex::new(CANONICAL_URL_PATTERN)?.captures(&body) {
        let canonical = &captures[1];
        if let Some(watch_match) = Regex::new(WATCH_URL_PATTERN)?.captures(canonical) {
            return Ok(watch_match[1].to_string());
        }
    }

    if let Some(captures) = Regex::new(VIDEO_ID_PATTERN)?.captures(&body) {
        let video_id = &captures[1];
        let is_live = body.contains("\"isLive\":true")
            || body.contains("\"isLiveNow\":true")
            || body.contains("\"liveStreamability\"");
        if is_live {
            return Ok(video_id.to_string());
        }
    }

    bail!("The selected YouTube channel has no active live stream")
}

async fn bootstrap_live_chat_session(client: &Client, video_id: &str) -> Result<LiveChatSession> {
    let url = format!("https://www.youtube.com/live_chat?v={video_id}");
    let response = client
        .get(&url)
        .header(USER_AGENT, BROWSER_USER_AGENT)
        .header(ACCEPT_LANGUAGE, BROWSER_ACCEPT_LANGUAGE)
        .send()
        .await
        .with_context(|| {
            format!("Failed to request YouTube live chat page for video {video_id}")
        })?;

    let body = response
        .text()
        .await
        .context("Failed to read YouTube live chat HTML response")?;

    let api_key = Regex::new(API_KEY_PATTERN)?
        .captures(&body)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
        .unwrap_or_else(|| DEFAULT_INNERTUBE_API_KEY.to_string());

    let initial_data_raw = Regex::new(INITIAL_DATA_PATTERN)?
        .captures(&body)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str())
        .ok_or_else(|| anyhow::anyhow!("Could not find ytInitialData in live chat page"))?;

    let initial_data: serde_json::Value = serde_json::from_str(initial_data_raw)
        .context("Failed to parse ytInitialData JSON from live chat page")?;

    if let Some(message_text) = initial_data
        .pointer("/contents/messageRenderer/text")
        .map(extract_runs)
        .filter(|t| !t.is_empty())
    {
        bail!("Live chat is not available for this stream: {message_text}");
    }

    let continuations = initial_data
        .pointer("/contents/liveChatRenderer/continuations")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow::anyhow!("No live chat continuation found in ytInitialData"))?;

    let (continuation_token, _) = parse_continuations(continuations).ok_or_else(|| {
        anyhow::anyhow!("Could not extract continuation token from live chat page")
    })?;

    Ok(LiveChatSession {
        api_key,
        continuation_token,
        video_id: video_id.to_string(),
    })
}

struct InnerTubeFetchResult {
    messages: Vec<IncomingChatMessage>,
    next_continuation_token: String,
    timeout_millis: u64,
}

#[derive(Debug)]
enum PollFailure {
    SessionExpired(anyhow::Error),
    Retry(anyhow::Error),
}

async fn fetch_innertube_page(
    client: &Client,
    session: &LiveChatSession,
) -> std::result::Result<InnerTubeFetchResult, PollFailure> {
    let url = format!("{INNERTUBE_LIVE_CHAT_URL}?key={}", session.api_key);
    let payload = serde_json::json!({
        "context": {
            "client": {
                "clientName": "WEB",
                "clientVersion": INNERTUBE_CLIENT_VERSION
            }
        },
        "continuation": session.continuation_token
    });

    let response = client
        .post(&url)
        .header(USER_AGENT, BROWSER_USER_AGENT)
        .header(ACCEPT_LANGUAGE, BROWSER_ACCEPT_LANGUAGE)
        .json(&payload)
        .send()
        .await
        .context("Failed to call YouTube InnerTube live chat endpoint")
        .map_err(PollFailure::Retry)?;

    let status = response.status();
    if !status.is_success() {
        let body = response
            .text()
            .await
            .context("Failed to read YouTube InnerTube error response")
            .map_err(PollFailure::Retry)?;
        let error = anyhow::anyhow!(
            "YouTube InnerTube endpoint returned {}: {}",
            status,
            body.chars().take(400).collect::<String>()
        );
        return if status.as_u16() == 404 {
            Err(PollFailure::SessionExpired(error))
        } else {
            Err(PollFailure::Retry(error))
        };
    }

    let data: serde_json::Value = response
        .json()
        .await
        .context("Failed to parse InnerTube JSON response")
        .map_err(PollFailure::Retry)?;

    let live_chat_continuation = data
        .pointer("/continuationContents/liveChatContinuation")
        .ok_or_else(|| {
            PollFailure::SessionExpired(anyhow::anyhow!(
                "InnerTube response did not contain liveChatContinuation"
            ))
        })?;

    let continuations = live_chat_continuation
        .get("continuations")
        .and_then(|v| v.as_array())
        .ok_or_else(|| {
            PollFailure::SessionExpired(anyhow::anyhow!("No continuations in liveChatContinuation"))
        })?;

    let (next_continuation_token, timeout_millis) =
        parse_continuations(continuations).ok_or_else(|| {
            PollFailure::SessionExpired(anyhow::anyhow!("Failed to parse next continuation token"))
        })?;

    let actions = live_chat_continuation
        .get("actions")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let mut messages = Vec::new();
    for action in actions {
        if let Some(msg) = parse_action_item(&action) {
            messages.push(msg);
        }
    }

    Ok(InnerTubeFetchResult {
        messages,
        next_continuation_token,
        timeout_millis: timeout_millis.unwrap_or(3000),
    })
}

pub fn parse_continuations(continuations: &[serde_json::Value]) -> Option<(String, Option<u64>)> {
    for item in continuations {
        let candidate = item
            .get("invalidationContinuationData")
            .or_else(|| item.get("timedContinuationData"))
            .or_else(|| item.get("reloadContinuationData"))
            .or_else(|| item.get("liveChatReplayContinuationData"));

        if let Some(data) = candidate
            && let Some(token) = data.get("continuation").and_then(|c| c.as_str())
        {
            let timeout = data.get("timeoutMs").and_then(|t| t.as_u64());
            return Some((token.to_string(), timeout));
        }
    }
    None
}

pub fn parse_action_item(action: &serde_json::Value) -> Option<IncomingChatMessage> {
    let (renderer, kind) = action_renderer(action)?;
    parse_renderer(renderer, kind)
}

fn action_renderer(action: &serde_json::Value) -> Option<(&serde_json::Value, MessageKind)> {
    let item = action
        .pointer("/addChatItemAction/item")
        .or_else(|| action.pointer("/addLiveChatTickerItemAction/item"))
        .or_else(|| action.pointer("/replayChatItemAction/actions/0/addChatItemAction/item"))?;

    const RENDERERS: [(&str, MessageKind); 5] = [
        ("liveChatTextMessageRenderer", MessageKind::Text),
        ("liveChatPaidMessageRenderer", MessageKind::Paid),
        ("liveChatMembershipItemRenderer", MessageKind::Membership),
        ("liveChatPaidStickerRenderer", MessageKind::Sticker),
        ("giftMessageViewModel", MessageKind::Gift),
    ];
    RENDERERS
        .into_iter()
        .find_map(|(name, kind)| item.get(name).map(|renderer| (renderer, kind)))
}

#[derive(Clone, Copy)]
enum MessageKind {
    Text,
    Paid,
    Membership,
    Sticker,
    Gift,
}

struct CommonFields {
    external_id: String,
    author: String,
    avatar_url: Option<String>,
    sent_at: Option<String>,
}

fn parse_renderer(renderer: &serde_json::Value, kind: MessageKind) -> Option<IncomingChatMessage> {
    let CommonFields {
        external_id,
        author,
        avatar_url,
        sent_at,
    } = common_fields(renderer, kind)?;
    let parts = renderer_parts(renderer, kind);
    let text = parts_text(&parts);
    Some(IncomingChatMessage {
        source: Source::YouTube,
        external_id,
        author,
        user_id: renderer
            .get("authorExternalChannelId")
            .and_then(|id| id.as_str())
            .map(str::to_owned),
        text,
        parts,
        avatar_url,
        sent_at,
    })
}

fn common_fields(renderer: &serde_json::Value, kind: MessageKind) -> Option<CommonFields> {
    let external_id = renderer.get("id")?.as_str()?.trim().to_string();
    let author = renderer
        .get("authorName")
        .map(extract_runs)
        .filter(|author| !author.trim().is_empty())
        .unwrap_or_else(|| "YouTube viewer".to_string());
    let avatar_field = match kind {
        MessageKind::Gift => "authorAvatar",
        _ => "authorPhoto",
    };
    let avatar_url = renderer.get(avatar_field).and_then(extract_avatar);
    let sent_at = renderer
        .get("timestampUsec")
        .and_then(|value| value.as_str())
        .and_then(format_timestamp_usec);
    Some(CommonFields {
        external_id,
        author,
        avatar_url,
        sent_at,
    })
}

fn renderer_parts(renderer: &serde_json::Value, kind: MessageKind) -> Vec<ChatMessagePart> {
    match kind {
        MessageKind::Text => renderer
            .get("message")
            .map(extract_parts)
            .unwrap_or_default(),
        MessageKind::Paid => {
            let amount = purchase_amount(renderer, "Super Chat");
            let body = renderer
                .get("message")
                .map(extract_parts)
                .unwrap_or_default();
            let mut parts = vec![ChatMessagePart::Text(format!("[Super Chat {amount}]"))];
            if !body.is_empty() {
                parts.push(ChatMessagePart::Text(" ".to_string()));
                parts.extend(body);
            }
            parts
        }
        MessageKind::Membership => {
            let header = renderer
                .get("headerSubtext")
                .map(extract_parts)
                .or_else(|| renderer.get("headerPrimaryText").map(extract_parts))
                .unwrap_or_else(|| vec![ChatMessagePart::Text("Joined membership".to_string())]);
            let mut parts = vec![ChatMessagePart::Text("[Member] ".to_string())];
            parts.extend(header);
            parts
        }
        MessageKind::Sticker => vec![ChatMessagePart::Text(format!(
            "[Super Sticker {}]",
            purchase_amount(renderer, "Super Sticker")
        ))],
        MessageKind::Gift => renderer.get("text").map(extract_parts).unwrap_or_default(),
    }
}

fn parts_text(parts: &[ChatMessagePart]) -> String {
    parts
        .iter()
        .map(|part| match part {
            ChatMessagePart::Text(text) => text.as_str(),
            ChatMessagePart::Emoji { alt, .. } => alt.as_str(),
        })
        .collect()
}

fn purchase_amount<'a>(renderer: &'a serde_json::Value, fallback: &'a str) -> &'a str {
    renderer
        .pointer("/purchaseAmountText/simpleText")
        .and_then(|value| value.as_str())
        .unwrap_or(fallback)
}

fn extract_runs(value: &serde_json::Value) -> String {
    parts_text(&extract_parts(value))
}

fn extract_parts(value: &serde_json::Value) -> Vec<ChatMessagePart> {
    if let Some(s) = value.as_str() {
        return vec![ChatMessagePart::Text(s.to_string())];
    }
    if let Some(s) = value.get("simpleText").and_then(|v| v.as_str()) {
        return vec![ChatMessagePart::Text(s.to_string())];
    }
    if let Some(s) = value.get("content").and_then(|v| v.as_str()) {
        return vec![ChatMessagePart::Text(s.to_string())];
    }
    if let Some(runs) = value.get("runs").and_then(|v| v.as_array()) {
        let mut parts = Vec::new();
        for run in runs {
            if let Some(text) = run.get("text").and_then(|t| t.as_str()) {
                parts.push(ChatMessagePart::Text(text.to_string()));
            } else if let Some(emoji) = run.get("emoji") {
                let alt = emoji
                    .get("emojiId")
                    .and_then(|e| e.as_str())
                    .or_else(|| emoji.pointer("/shortcuts/0").and_then(|s| s.as_str()))
                    .unwrap_or("emoji");
                if let Some(url) = extract_emoji_url(emoji) {
                    parts.push(ChatMessagePart::Emoji {
                        alt: alt.to_string(),
                        url,
                    });
                } else {
                    parts.push(ChatMessagePart::Text(alt.to_string()));
                }
            }
        }
        return parts;
    }
    Vec::new()
}

fn extract_emoji_url(emoji: &serde_json::Value) -> Option<String> {
    emoji
        .pointer("/image/thumbnails")
        .and_then(|thumbnails| thumbnails.as_array())
        .and_then(|thumbnails| thumbnails.last().or_else(|| thumbnails.first()))
        .and_then(|thumbnail| thumbnail.get("url"))
        .and_then(|url| url.as_str())
        .filter(|url| {
            reqwest::Url::parse(url)
                .map(|url| matches!(url.scheme(), "http" | "https"))
                .unwrap_or(false)
        })
        .map(str::to_string)
}

fn extract_avatar(value: &serde_json::Value) -> Option<String> {
    if let Some(thumbnails) = value.get("thumbnails").and_then(|v| v.as_array()) {
        return thumbnails
            .last()
            .or_else(|| thumbnails.first())
            .and_then(|t| t.get("url"))
            .and_then(|u| u.as_str())
            .map(|s| s.to_string());
    }
    if let Some(sources) = value
        .pointer("/avatarViewModel/image/sources")
        .and_then(|v| v.as_array())
    {
        return sources
            .last()
            .or_else(|| sources.first())
            .and_then(|t| t.get("url"))
            .and_then(|u| u.as_str())
            .map(|s| s.to_string());
    }
    None
}

fn format_timestamp_usec(ts_str: &str) -> Option<String> {
    let usec = ts_str.parse::<i128>().ok()?;
    let nanos = usec.checked_mul(1_000)?;
    time::OffsetDateTime::from_unix_timestamp_nanos(nanos)
        .ok()
        .and_then(|dt| {
            dt.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_various_channel_inputs() {
        assert_eq!(
            normalize_channel_url("LofiGirl").unwrap(),
            "https://www.youtube.com/@LofiGirl/live"
        );
        assert_eq!(
            normalize_channel_url("@LofiGirl").unwrap(),
            "https://www.youtube.com/@LofiGirl/live"
        );
        assert_eq!(
            normalize_channel_url("UCkszU2WH9gy1mb0dV-11UJg").unwrap(),
            "https://www.youtube.com/channel/UCkszU2WH9gy1mb0dV-11UJg/live"
        );
        assert_eq!(
            normalize_channel_url("https://www.youtube.com/@LofiGirl").unwrap(),
            "https://www.youtube.com/@LofiGirl/live"
        );
    }

    #[test]
    fn extracts_video_ids_from_urls_and_raw_strings() {
        assert_eq!(
            extract_video_id("rFZHOHl-L8A").as_deref(),
            Some("rFZHOHl-L8A")
        );
        assert_eq!(
            extract_video_id("https://www.youtube.com/watch?v=rFZHOHl-L8A").as_deref(),
            Some("rFZHOHl-L8A")
        );
        assert_eq!(
            extract_video_id("https://youtu.be/rFZHOHl-L8A").as_deref(),
            Some("rFZHOHl-L8A")
        );
        assert_eq!(extract_video_id("invalid-length-id"), None);
    }

    #[test]
    fn parses_innertube_text_message() {
        let action = serde_json::json!({
            "addChatItemAction": {
                "item": {
                    "liveChatTextMessageRenderer": {
                        "id": "msg-123",
                        "authorExternalChannelId": "UC123",
                        "authorName": {
                            "simpleText": "@Alice"
                        },
                        "authorPhoto": {
                            "thumbnails": [{ "url": "https://example.com/avatar.jpg" }]
                        },
                        "message": {
                            "runs": [
                                { "text": "Hello world " },
                                {
                                    "emoji": {
                                        "emojiId": "😊",
                                        "image": {
                                            "thumbnails": [
                                                { "url": "https://example.com/emoji-small.png" },
                                                { "url": "https://example.com/emoji.png" }
                                            ]
                                        }
                                    }
                                }
                            ]
                        },
                        "timestampUsec": "1788101242184427"
                    }
                }
            }
        });

        let parsed = parse_action_item(&action).expect("should parse message");
        assert_eq!(parsed.source, Source::YouTube);
        assert_eq!(parsed.external_id, "msg-123");
        assert_eq!(parsed.author, "@Alice");
        assert_eq!(parsed.user_id.as_deref(), Some("UC123"));
        assert_eq!(parsed.text, "Hello world 😊");
        assert_eq!(
            parsed.parts,
            vec![
                ChatMessagePart::Text("Hello world ".into()),
                ChatMessagePart::Emoji {
                    alt: "😊".into(),
                    url: "https://example.com/emoji.png".into(),
                },
            ]
        );
        assert_eq!(
            parsed.avatar_url.as_deref(),
            Some("https://example.com/avatar.jpg")
        );
        assert!(parsed.sent_at.is_some());
    }

    #[test]
    fn parses_superchat_and_gift_messages() {
        let superchat = serde_json::json!({
            "addChatItemAction": {
                "item": {
                    "liveChatPaidMessageRenderer": {
                        "id": "superchat-456",
                        "authorName": { "simpleText": "Supporter" },
                        "purchaseAmountText": { "simpleText": "$10.00" },
                        "message": { "runs": [{ "text": "Keep it up!" }] },
                        "timestampUsec": "1788101242184427"
                    }
                }
            }
        });

        let parsed = parse_action_item(&superchat).expect("should parse superchat");
        assert_eq!(parsed.text, "[Super Chat $10.00] Keep it up!");

        let gift = serde_json::json!({
            "addChatItemAction": {
                "item": {
                    "giftMessageViewModel": {
                        "id": "gift-789",
                        "authorName": { "content": "@Generous" },
                        "text": { "content": "sent Sparkles" }
                    }
                }
            }
        });

        let parsed_gift = parse_action_item(&gift).expect("should parse gift");
        assert_eq!(parsed_gift.author, "@Generous");
        assert_eq!(parsed_gift.text, "sent Sparkles");
    }

    #[test]
    fn parses_continuations_token_and_timeout() {
        let continuations = vec![serde_json::json!({
            "invalidationContinuationData": {
                "continuation": "token_abc123",
                "timeoutMs": 4500
            }
        })];

        let (token, timeout) =
            parse_continuations(&continuations).expect("should extract continuation");
        assert_eq!(token, "token_abc123");
        assert_eq!(timeout, Some(4500));
    }

    #[tokio::test]
    async fn run_waits_until_stream_is_live_and_pauses_when_offline() {
        use std::pin::Pin;
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Default)]
        struct RecordingSink {
            states: Arc<Mutex<Vec<(YouTubeIngestState, String)>>>,
        }

        impl YouTubeChatSink for RecordingSink {
            fn enqueue(
                &self,
                _message: IncomingChatMessage,
            ) -> Pin<Box<dyn std::future::Future<Output = Result<EnqueueOutcome>> + Send + '_>>
            {
                Box::pin(async { Ok(EnqueueOutcome::Accepted) })
            }

            fn update_youtube_status(
                &self,
                state: YouTubeIngestState,
                detail: String,
                _last_success_at_unix_ms: Option<u64>,
                _newly_received: Option<u64>,
            ) {
                self.states.lock().unwrap().push((state, detail));
            }
        }

        let (status_tx, status_rx) = watch::channel(StreamStatus {
            state: StreamState::Offline,
        });
        let sink = RecordingSink::default();
        let config = YouTubeChatConfig {
            target: YouTubeChatTarget::Channel("UC1234567890123456789012".to_string()),
            min_poll_interval: Duration::from_secs(5),
            adaptive_polling: true,
            oauth: None,
            stream_status: Some(status_rx),
        };

        let task = tokio::spawn(run(Client::new(), sink.clone(), config));
        tokio::time::sleep(Duration::from_millis(50)).await;

        {
            let states = sink.states.lock().unwrap();
            assert_eq!(states.len(), 1);
            assert_eq!(states[0].0, YouTubeIngestState::Off);
            assert!(states[0].1.contains("Waiting for stream to go live"));
        }

        // Going offline/preparing should keep it idle.
        status_tx
            .send(StreamStatus {
                state: StreamState::Preparing,
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(sink.states.lock().unwrap().len(), 1);

        // Dropping the sender while waiting should exit cleanly.
        drop(status_tx);
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("task should exit when stream_status closes")
            .unwrap();
    }
}
