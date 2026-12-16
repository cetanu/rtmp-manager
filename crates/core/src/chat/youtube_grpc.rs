//! YouTube Live Chat gRPC `liveChatMessages.streamList` client with OAuth discovery.
//!
//! Uses `tonic` + `prost` with hand-written message definitions matching Google's official
//! `stream_list.proto` (`youtube.api.v3.V3DataLiveChatMessageService/StreamList`).

use crate::chat::types::{
    ChatMessagePart, EnqueueOutcome, IncomingChatMessage, Source, YouTubeChatConfig,
    YouTubeChatSink, YouTubeChatTarget, YouTubeIngestState, YouTubeOAuthConfig,
};
use crate::chat::youtube::extract_video_id;
use crate::platforms::StreamPlatform;
use crate::platforms::youtube::YouTubePlatform;
use crate::util::now_unix_ms;
use anyhow::{Context, Result};
use prost::Message;
use reqwest::Client;
use serde::Deserialize;
use std::time::Duration;
use tonic::Code;
use tonic::metadata::MetadataValue;
use tonic::transport::{Channel, ClientTlsConfig};
use tonic_prost::ProstCodec;

const YOUTUBE_GRPC_ENDPOINT: &str = "https://youtube.googleapis.com:443";
const STREAM_LIST_PATH: &str = "/youtube.api.v3.V3DataLiveChatMessageService/StreamList";
const YOUTUBE_BROADCASTS_URL: &str = "https://youtube.googleapis.com/youtube/v3/liveBroadcasts";
const YOUTUBE_VIDEOS_URL: &str = "https://youtube.googleapis.com/youtube/v3/videos";

pub(crate) const STREAM_LIST_RECONNECT_DELAY: Duration = Duration::from_secs(2);
const RESOLVE_RETRY_DELAY: Duration = Duration::from_secs(5);
const MAX_CONSECUTIVE_TRANSIENT_ERRORS: u32 = 3;

// Message type constants from `LiveChatMessageSnippet.TypeWrapper.Type` in `stream_list.proto`.
const MSG_TYPE_TEXT: i32 = 1;
const MSG_TYPE_TOMBSTONE: i32 = 2;
const MSG_TYPE_CHAT_ENDED: i32 = 4;
const MSG_TYPE_NEW_SPONSOR: i32 = 7;
const MSG_TYPE_USER_BANNED: i32 = 10;
const MSG_TYPE_SUPER_CHAT: i32 = 15;
const MSG_TYPE_SUPER_STICKER: i32 = 16;
const MSG_TYPE_MEMBER_MILESTONE: i32 = 17;
const MSG_TYPE_MEMBERSHIP_GIFTING: i32 = 18;
const MSG_TYPE_GIFT_MEMBERSHIP_RECEIVED: i32 = 19;
const MSG_TYPE_GIFT: i32 = 21;

// ---------------------------------------------------------------------------
// Protobuf definitions matching Google's official `stream_list.proto`
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, Message)]
pub(crate) struct LiveChatMessageListRequest {
    #[prost(string, optional, tag = "1")]
    pub live_chat_id: Option<String>,
    #[prost(string, optional, tag = "2")]
    pub hl: Option<String>,
    #[prost(uint32, optional, tag = "3")]
    pub profile_image_size: Option<u32>,
    #[prost(uint32, optional, tag = "98")]
    pub max_results: Option<u32>,
    #[prost(string, optional, tag = "99")]
    pub page_token: Option<String>,
    #[prost(string, repeated, tag = "100")]
    pub part: Vec<String>,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct LiveChatMessageListResponse {
    #[prost(string, optional, tag = "200")]
    pub kind: Option<String>,
    #[prost(string, optional, tag = "201")]
    pub etag: Option<String>,
    #[prost(string, optional, tag = "2")]
    pub offline_at: Option<String>,
    #[prost(string, optional, tag = "100602")]
    pub next_page_token: Option<String>,
    #[prost(message, repeated, tag = "1007")]
    pub items: Vec<LiveChatMessage>,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct LiveChatMessage {
    #[prost(string, optional, tag = "101")]
    pub id: Option<String>,
    #[prost(message, optional, tag = "2")]
    pub snippet: Option<LiveChatMessageSnippet>,
    #[prost(message, optional, tag = "3")]
    pub author_details: Option<LiveChatMessageAuthorDetails>,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct LiveChatMessageAuthorDetails {
    #[prost(string, optional, tag = "10101")]
    pub channel_id: Option<String>,
    #[prost(string, optional, tag = "103")]
    pub display_name: Option<String>,
    #[prost(string, optional, tag = "104")]
    pub profile_image_url: Option<String>,
    #[prost(bool, optional, tag = "4")]
    pub is_verified: Option<bool>,
    #[prost(bool, optional, tag = "5")]
    pub is_chat_owner: Option<bool>,
    #[prost(bool, optional, tag = "6")]
    pub is_chat_sponsor: Option<bool>,
    #[prost(bool, optional, tag = "7")]
    pub is_chat_moderator: Option<bool>,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct LiveChatMessageSnippet {
    #[prost(int32, optional, tag = "1")]
    pub r#type: Option<i32>,
    #[prost(string, optional, tag = "4")]
    pub published_at: Option<String>,
    #[prost(string, optional, tag = "16")]
    pub display_message: Option<String>,
    #[prost(bool, optional, tag = "17")]
    pub has_display_content: Option<bool>,
    #[prost(message, optional, tag = "19")]
    pub text_message_details: Option<LiveChatTextMessageDetails>,
    #[prost(message, optional, tag = "27")]
    pub super_chat_details: Option<LiveChatSuperChatDetails>,
    #[prost(message, optional, tag = "28")]
    pub super_sticker_details: Option<LiveChatSuperStickerDetails>,
    #[prost(message, optional, tag = "29")]
    pub new_sponsor_details: Option<LiveChatNewSponsorDetails>,
    #[prost(message, optional, tag = "30")]
    pub member_milestone_chat_details: Option<LiveChatMemberMilestoneChatDetails>,
    #[prost(message, optional, tag = "31")]
    pub membership_gifting_details: Option<LiveChatMembershipGiftingDetails>,
    #[prost(message, optional, tag = "32")]
    pub gift_membership_received_details: Option<LiveChatGiftMembershipReceivedDetails>,
    #[prost(message, optional, tag = "34")]
    pub gift_details: Option<LiveChatGiftDetails>,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct LiveChatTextMessageDetails {
    #[prost(string, optional, tag = "1")]
    pub message_text: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct LiveChatSuperChatDetails {
    #[prost(string, optional, tag = "3")]
    pub amount_display_string: Option<String>,
    #[prost(string, optional, tag = "4")]
    pub user_comment: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct LiveChatSuperStickerDetails {
    #[prost(string, optional, tag = "3")]
    pub amount_display_string: Option<String>,
    #[prost(message, optional, tag = "5")]
    pub super_sticker_metadata: Option<SuperStickerMetadata>,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct SuperStickerMetadata {
    #[prost(string, optional, tag = "2")]
    pub alt_text: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct LiveChatNewSponsorDetails {
    #[prost(string, optional, tag = "1")]
    pub member_level_name: Option<String>,
    #[prost(bool, optional, tag = "2")]
    pub is_upgrade: Option<bool>,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct LiveChatMemberMilestoneChatDetails {
    #[prost(string, optional, tag = "1")]
    pub member_level_name: Option<String>,
    #[prost(uint32, optional, tag = "2")]
    pub member_month: Option<u32>,
    #[prost(string, optional, tag = "3")]
    pub user_comment: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct LiveChatMembershipGiftingDetails {
    #[prost(int32, optional, tag = "1")]
    pub gift_memberships_count: Option<i32>,
    #[prost(string, optional, tag = "2")]
    pub gift_memberships_level_name: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct LiveChatGiftMembershipReceivedDetails {
    #[prost(string, optional, tag = "1")]
    pub member_level_name: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct LiveChatGiftDetails {
    #[prost(string, optional, tag = "1")]
    pub gift_name: Option<String>,
    #[prost(string, optional, tag = "5")]
    pub alt_text: Option<String>,
    #[prost(int32, optional, tag = "8")]
    pub combo_count: Option<i32>,
}

// ---------------------------------------------------------------------------
// REST discovery types (liveBroadcasts.list / videos.list)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct YouTubeListResponse<T> {
    #[serde(default = "Vec::new")]
    items: Vec<T>,
}

#[derive(Deserialize)]
struct BroadcastItem {
    id: String,
    snippet: Option<BroadcastSnippet>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BroadcastSnippet {
    live_chat_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VideoItem {
    id: String,
    live_streaming_details: Option<VideoLiveStreamingDetails>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VideoLiveStreamingDetails {
    active_live_chat_id: Option<String>,
}

#[derive(Deserialize)]
struct GoogleApiErrorEnvelope {
    error: Option<GoogleApiErrorBody>,
}

#[derive(Deserialize)]
struct GoogleApiErrorBody {
    message: Option<String>,
    #[serde(default)]
    errors: Vec<GoogleApiErrorReason>,
}

#[derive(Deserialize)]
struct GoogleApiErrorReason {
    reason: Option<String>,
}

/// Outcome returned when `run_stream_list` exits so the caller can decide whether to fall back.
#[derive(Debug)]
pub(crate) enum StreamListExit {
    /// Quota exceeded, OAuth unavailable/revoked, or API unavailable — switch to web polling.
    FallbackToWeb(String),
}

#[derive(Debug)]
struct ResolvedLiveChat {
    live_chat_id: String,
    label: String,
}

#[derive(Debug)]
enum ResolveError {
    FallbackToWeb(String),
    Retry(String),
}

/// Runs YouTube Live Chat ingestion via gRPC `liveChatMessages.streamList`.
///
/// Only returns when it needs to fall back to the InnerTube web poller (e.g., OAuth not
/// connected, quota exceeded, or repeated transport failures). Otherwise runs until cancelled.
pub(crate) async fn run_stream_list<S: YouTubeChatSink>(
    http: &Client,
    chat: &S,
    config: &YouTubeChatConfig,
    oauth_cfg: &YouTubeOAuthConfig,
) -> StreamListExit {
    let provider = YouTubePlatform.oauth_provider();

    // Verify we have a valid OAuth token up front; if not connected, immediately fall back.
    let initial_token = match oauth_cfg
        .oauth
        .valid_access_token(
            &oauth_cfg.target_id,
            &provider,
            &oauth_cfg.client_id,
            &oauth_cfg.client_secret,
        )
        .await
    {
        Ok(token) => token.access_token,
        Err(error) => {
            return StreamListExit::FallbackToWeb(format!(
                "Google OAuth not available ({error:#})"
            ));
        }
    };

    chat.update_youtube_status(
        YouTubeIngestState::Resolving,
        "Resolving active YouTube live chat via OAuth API".to_string(),
        None,
        None,
    );

    let resolved = match resolve_with_retry(http, chat, &config.target, &initial_token).await {
        Ok(resolved) => resolved,
        Err(reason) => return StreamListExit::FallbackToWeb(reason),
    };

    let channel = match connect_grpc_channel().await {
        Ok(channel) => channel,
        Err(error) => {
            return StreamListExit::FallbackToWeb(format!(
                "Failed to connect YouTube gRPC channel ({error:#})"
            ));
        }
    };

    chat.update_youtube_status(
        YouTubeIngestState::Connected,
        format!("Connected to YouTube gRPC streamList ({})", resolved.label),
        Some(now_unix_ms()),
        None,
    );

    enum GrpcLoopState {
        Streaming {
            resolved: ResolvedLiveChat,
            next_page_token: Option<String>,
            consecutive_transient_errors: u32,
        },
        ReResolving {
            detail: &'static str,
        },
    }

    let mut state = GrpcLoopState::Streaming {
        resolved,
        next_page_token: None,
        consecutive_transient_errors: 0,
    };

    loop {
        let access_token = match oauth_cfg
            .oauth
            .valid_access_token(
                &oauth_cfg.target_id,
                &provider,
                &oauth_cfg.client_id,
                &oauth_cfg.client_secret,
            )
            .await
        {
            Ok(token) => token.access_token,
            Err(error) => {
                return StreamListExit::FallbackToWeb(format!(
                    "OAuth token refresh failed ({error:#})"
                ));
            }
        };

        match &mut state {
            GrpcLoopState::Streaming {
                resolved,
                next_page_token,
                consecutive_transient_errors,
            } => match stream_once(
                channel.clone(),
                &access_token,
                resolved,
                next_page_token,
                chat,
            )
            .await
            {
                Ok(StreamCycleOutcome::Continue) => {
                    *consecutive_transient_errors = 0;
                    tokio::time::sleep(STREAM_LIST_RECONNECT_DELAY).await;
                }
                Ok(StreamCycleOutcome::ChatEnded) => {
                    state = GrpcLoopState::ReResolving {
                        detail: "YouTube live chat ended; re-resolving active broadcast...",
                    };
                }
                Err(status) => {
                    if should_fallback_on_status(&status) {
                        return StreamListExit::FallbackToWeb(format!(
                            "YouTube gRPC streamList returned {:?}: {}",
                            status.code(),
                            status.message()
                        ));
                    }

                    if status.code() == Code::NotFound {
                        state = GrpcLoopState::ReResolving {
                            detail: "YouTube live chat not found; re-resolving broadcast...",
                        };
                        continue;
                    }

                    *consecutive_transient_errors =
                        consecutive_transient_errors.saturating_add(1);
                    if *consecutive_transient_errors >= MAX_CONSECUTIVE_TRANSIENT_ERRORS {
                        return StreamListExit::FallbackToWeb(format!(
                            "YouTube gRPC streamList failed {consecutive_transient_errors} times ({:?}: {})",
                            status.code(),
                            status.message()
                        ));
                    }

                    let backoff =
                        STREAM_LIST_RECONNECT_DELAY * (1 << (*consecutive_transient_errors - 1));
                    let detail = format!(
                        "YouTube gRPC streamList error ({:?}: {}). Retrying in {}s",
                        status.code(),
                        status.message(),
                        backoff.as_secs()
                    );
                    tracing::warn!("{detail}");
                    chat.update_youtube_status(YouTubeIngestState::Error, detail, None, None);
                    tokio::time::sleep(backoff).await;
                }
            },
            GrpcLoopState::ReResolving { detail } => {
                chat.update_youtube_status(
                    YouTubeIngestState::Resolving,
                    (*detail).to_string(),
                    None,
                    None,
                );
                tokio::time::sleep(RESOLVE_RETRY_DELAY).await;
                match resolve_with_retry(http, chat, &config.target, &access_token).await {
                    Ok(new_resolved) => {
                        state = GrpcLoopState::Streaming {
                            resolved: new_resolved,
                            next_page_token: None,
                            consecutive_transient_errors: 0,
                        };
                    }
                    Err(reason) => return StreamListExit::FallbackToWeb(reason),
                }
            }
        }
    }
}

enum StreamCycleOutcome {
    Continue,
    ChatEnded,
}

async fn connect_grpc_channel() -> Result<Channel> {
    let tls = ClientTlsConfig::new().with_webpki_roots();
    Channel::from_static(YOUTUBE_GRPC_ENDPOINT)
        .tls_config(tls)
        .context("Failed to configure TLS for YouTube gRPC endpoint")?
        .connect_timeout(Duration::from_secs(10))
        .connect()
        .await
        .context("Failed to connect to YouTube gRPC endpoint")
}

async fn stream_once<S: YouTubeChatSink>(
    channel: Channel,
    access_token: &str,
    resolved: &ResolvedLiveChat,
    next_page_token: &mut Option<String>,
    chat: &S,
) -> std::result::Result<StreamCycleOutcome, tonic::Status> {
    let mut grpc = tonic::client::Grpc::new(channel);
    grpc.ready()
        .await
        .map_err(|error| tonic::Status::unavailable(format!("gRPC channel not ready: {error}")))?;

    let mut request = tonic::Request::new(LiveChatMessageListRequest {
        live_chat_id: Some(resolved.live_chat_id.clone()),
        hl: None,
        profile_image_size: None,
        max_results: Some(200),
        page_token: next_page_token.clone(),
        part: vec![
            "id".to_string(),
            "snippet".to_string(),
            "authorDetails".to_string(),
        ],
    });
    let bearer = MetadataValue::try_from(format!("Bearer {access_token}")).map_err(|error| {
        tonic::Status::unauthenticated(format!("Invalid OAuth bearer token metadata: {error}"))
    })?;
    request.metadata_mut().insert("authorization", bearer);

    let path = http::uri::PathAndQuery::from_static(STREAM_LIST_PATH);
    let codec = ProstCodec::<LiveChatMessageListRequest, LiveChatMessageListResponse>::default();
    let mut stream = grpc
        .server_streaming(request, path, codec)
        .await?
        .into_inner();

    let mut total_accepted = 0_u64;
    let mut chat_ended = false;

    while let Some(response) = stream.message().await? {
        if let Some(token) = response
            .next_page_token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            *next_page_token = Some(token.to_string());
        }

        if response
            .offline_at
            .as_deref()
            .is_some_and(|v| !v.trim().is_empty())
        {
            chat_ended = true;
        }

        let mut batch_accepted = 0_u64;
        for item in response.items {
            if item.snippet.as_ref().and_then(|s| s.r#type) == Some(MSG_TYPE_CHAT_ENDED) {
                chat_ended = true;
                continue;
            }
            let Some(incoming) = live_chat_message_to_incoming(item) else {
                continue;
            };
            if incoming.text.trim().is_empty() {
                continue;
            }
            match chat.enqueue(incoming).await {
                Ok(EnqueueOutcome::Accepted) => {
                    batch_accepted += 1;
                    total_accepted += 1;
                }
                Ok(EnqueueOutcome::Duplicate | EnqueueOutcome::Dropped) => {}
                Err(error) => {
                    tracing::warn!("Discarding invalid YouTube gRPC chat message: {error}");
                }
            }
        }

        let detail = if batch_accepted == 0 {
            format!("Streaming via gRPC streamList ({})", resolved.label)
        } else {
            format!(
                "Received {batch_accepted} message(s) via gRPC streamList ({})",
                resolved.label
            )
        };
        chat.update_youtube_status(
            YouTubeIngestState::Polling,
            detail,
            Some(now_unix_ms()),
            Some(batch_accepted),
        );

        if chat_ended {
            return Ok(StreamCycleOutcome::ChatEnded);
        }
    }

    if total_accepted == 0 {
        chat.update_youtube_status(
            YouTubeIngestState::Polling,
            format!(
                "Streaming via gRPC streamList ({}); reconnecting in {}s",
                resolved.label,
                STREAM_LIST_RECONNECT_DELAY.as_secs()
            ),
            Some(now_unix_ms()),
            Some(0),
        );
    }

    Ok(StreamCycleOutcome::Continue)
}

async fn resolve_with_retry<S: YouTubeChatSink>(
    http: &Client,
    chat: &S,
    target: &YouTubeChatTarget,
    access_token: &str,
) -> std::result::Result<ResolvedLiveChat, String> {
    const MAX_ATTEMPTS: u32 = 3;
    for attempt in 1..=MAX_ATTEMPTS {
        match resolve_live_chat_id(http, access_token, target).await {
            Ok(resolved) => return Ok(resolved),
            Err(ResolveError::FallbackToWeb(reason)) => return Err(reason),
            Err(ResolveError::Retry(reason)) => {
                if attempt == MAX_ATTEMPTS {
                    return Err(reason);
                }
                let detail = format!(
                    "Waiting for active YouTube broadcast ({reason}); retrying in {}s ({attempt}/{MAX_ATTEMPTS})",
                    RESOLVE_RETRY_DELAY.as_secs()
                );
                tracing::info!("{detail}");
                chat.update_youtube_status(YouTubeIngestState::Resolving, detail, None, None);
                tokio::time::sleep(RESOLVE_RETRY_DELAY).await;
            }
        }
    }
    Err("Could not resolve active YouTube broadcast via OAuth API".to_string())
}

async fn resolve_live_chat_id(
    http: &Client,
    access_token: &str,
    target: &YouTubeChatTarget,
) -> std::result::Result<ResolvedLiveChat, ResolveError> {
    match target {
        YouTubeChatTarget::LiveChat(chat_id) => {
            if let Some(video_id) = extract_video_id(chat_id) {
                resolve_video_live_chat_id(http, access_token, &video_id).await
            } else {
                Ok(ResolvedLiveChat {
                    live_chat_id: chat_id.clone(),
                    label: "live_chat".to_string(),
                })
            }
        }
        YouTubeChatTarget::Video(video_input) => {
            let video_id = extract_video_id(video_input).ok_or_else(|| {
                ResolveError::FallbackToWeb(format!("Invalid YouTube video ID: {video_input}"))
            })?;
            resolve_video_live_chat_id(http, access_token, &video_id).await
        }
        YouTubeChatTarget::Channel(_) => resolve_active_broadcast_chat_id(http, access_token).await,
    }
}

async fn resolve_active_broadcast_chat_id(
    http: &Client,
    access_token: &str,
) -> std::result::Result<ResolvedLiveChat, ResolveError> {
    let response = http
        .get(YOUTUBE_BROADCASTS_URL)
        .bearer_auth(access_token)
        .query(&[
            ("part", "snippet"),
            ("broadcastStatus", "active"),
            ("mine", "true"),
        ])
        .send()
        .await
        .map_err(|e| ResolveError::Retry(format!("liveBroadcasts.list request failed: {e}")))?;

    let body = check_rest_response(response, "liveBroadcasts.list").await?;
    let parsed: YouTubeListResponse<BroadcastItem> =
        serde_json::from_slice(&body).map_err(|e| {
            ResolveError::FallbackToWeb(format!("Invalid liveBroadcasts.list JSON: {e}"))
        })?;

    for item in parsed.items {
        if let Some(live_chat_id) = item
            .snippet
            .and_then(|s| s.live_chat_id)
            .filter(|id| !id.trim().is_empty())
        {
            return Ok(ResolvedLiveChat {
                live_chat_id,
                label: item.id,
            });
        }
    }

    Err(ResolveError::Retry(
        "No active YouTube broadcast with live chat found yet".to_string(),
    ))
}

async fn resolve_video_live_chat_id(
    http: &Client,
    access_token: &str,
    video_id: &str,
) -> std::result::Result<ResolvedLiveChat, ResolveError> {
    let response = http
        .get(YOUTUBE_VIDEOS_URL)
        .bearer_auth(access_token)
        .query(&[("part", "liveStreamingDetails"), ("id", video_id)])
        .send()
        .await
        .map_err(|e| ResolveError::Retry(format!("videos.list request failed: {e}")))?;

    let body = check_rest_response(response, "videos.list").await?;
    let parsed: YouTubeListResponse<VideoItem> = serde_json::from_slice(&body)
        .map_err(|e| ResolveError::FallbackToWeb(format!("Invalid videos.list JSON: {e}")))?;

    if let Some(item) = parsed.items.into_iter().next()
        && let Some(live_chat_id) = item
            .live_streaming_details
            .and_then(|d| d.active_live_chat_id)
            .filter(|id| !id.trim().is_empty())
    {
        return Ok(ResolvedLiveChat {
            live_chat_id,
            label: item.id,
        });
    }

    Err(ResolveError::Retry(format!(
        "Video {video_id} has no active liveChatId yet"
    )))
}

async fn check_rest_response(
    response: reqwest::Response,
    action: &str,
) -> std::result::Result<Vec<u8>, ResolveError> {
    let status = response.status();
    let body = response
        .bytes()
        .await
        .map_err(|e| ResolveError::Retry(format!("Failed to read {action} response: {e}")))?;
    if status.is_success() {
        return Ok(body.to_vec());
    }

    let parsed = serde_json::from_slice::<GoogleApiErrorEnvelope>(&body).ok();
    let reasons: Vec<String> = parsed
        .as_ref()
        .and_then(|env| env.error.as_ref())
        .map(|err| err.errors.iter().filter_map(|r| r.reason.clone()).collect())
        .unwrap_or_default();
    let message = parsed
        .as_ref()
        .and_then(|env| env.error.as_ref())
        .and_then(|err| err.message.clone())
        .unwrap_or_else(|| String::from_utf8_lossy(&body).trim().to_string());

    let is_quota_or_auth = status.as_u16() == 401
        || status.as_u16() == 403
        || reasons.iter().any(|r| {
            matches!(
                r.as_str(),
                "quotaExceeded"
                    | "dailyLimitExceeded"
                    | "userRateLimitExceeded"
                    | "accessNotConfigured"
                    | "forbidden"
            )
        });

    let detail = format!("{action} returned HTTP {status}: {message}");
    if is_quota_or_auth {
        Err(ResolveError::FallbackToWeb(detail))
    } else {
        Err(ResolveError::Retry(detail))
    }
}

pub(crate) fn should_fallback_on_status(status: &tonic::Status) -> bool {
    matches!(
        status.code(),
        Code::ResourceExhausted
            | Code::Unauthenticated
            | Code::PermissionDenied
            | Code::FailedPrecondition
            | Code::Unimplemented
    )
}

pub(crate) fn live_chat_message_to_incoming(msg: LiveChatMessage) -> Option<IncomingChatMessage> {
    let external_id = msg.id?.trim().to_string();
    if external_id.is_empty() {
        return None;
    }

    let snippet = msg.snippet?;
    if snippet.has_display_content == Some(false) {
        return None;
    }
    let msg_type = snippet.r#type.unwrap_or(MSG_TYPE_TEXT);
    if matches!(
        msg_type,
        MSG_TYPE_TOMBSTONE | MSG_TYPE_CHAT_ENDED | MSG_TYPE_USER_BANNED
    ) {
        return None;
    }

    let author_details = msg.author_details;
    let author = author_details
        .as_ref()
        .and_then(|a| a.display_name.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("YouTube viewer")
        .to_string();
    let user_id = author_details
        .as_ref()
        .and_then(|a| a.channel_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let avatar_url = author_details
        .as_ref()
        .and_then(|a| a.profile_image_url.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let text = format_snippet_text(msg_type, &snippet)?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }

    Some(IncomingChatMessage {
        source: Source::YouTube,
        external_id,
        author,
        user_id,
        text: trimmed.to_string(),
        parts: vec![ChatMessagePart::Text(trimmed.to_string())],
        avatar_url,
        sent_at: snippet
            .published_at
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
    })
}

fn format_snippet_text(msg_type: i32, snippet: &LiveChatMessageSnippet) -> Option<String> {
    match msg_type {
        MSG_TYPE_TEXT => snippet
            .text_message_details
            .as_ref()
            .and_then(|d| d.message_text.clone())
            .or_else(|| snippet.display_message.clone()),
        MSG_TYPE_SUPER_CHAT => {
            let details = snippet.super_chat_details.as_ref();
            let amount = details
                .and_then(|d| d.amount_display_string.as_deref())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Super Chat");
            let comment = details
                .and_then(|d| d.user_comment.as_deref())
                .map(str::trim)
                .unwrap_or("");
            if comment.is_empty() {
                Some(format!("[Super Chat {amount}]"))
            } else {
                Some(format!("[Super Chat {amount}] {comment}"))
            }
        }
        MSG_TYPE_SUPER_STICKER => {
            let details = snippet.super_sticker_details.as_ref();
            let amount = details
                .and_then(|d| d.amount_display_string.as_deref())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Super Sticker");
            let alt = details
                .and_then(|d| d.super_sticker_metadata.as_ref())
                .and_then(|m| m.alt_text.as_deref())
                .map(str::trim)
                .unwrap_or("");
            if alt.is_empty() {
                Some(format!("[Super Sticker {amount}]"))
            } else {
                Some(format!("[Super Sticker {amount}] {alt}"))
            }
        }
        MSG_TYPE_NEW_SPONSOR => {
            let level = snippet
                .new_sponsor_details
                .as_ref()
                .and_then(|d| d.member_level_name.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match level {
                Some(level) => Some(format!("[Membership] Joined {level}")),
                None => snippet
                    .display_message
                    .clone()
                    .or_else(|| Some("[Membership] New member".to_string())),
            }
        }
        MSG_TYPE_MEMBER_MILESTONE => {
            let details = snippet.member_milestone_chat_details.as_ref();
            let months = details.and_then(|d| d.member_month).unwrap_or(0);
            let comment = details
                .and_then(|d| d.user_comment.as_deref())
                .map(str::trim)
                .unwrap_or("");
            let prefix = if months > 0 {
                format!("[Membership {months}mo]")
            } else {
                "[Membership]".to_string()
            };
            if comment.is_empty() {
                Some(prefix)
            } else {
                Some(format!("{prefix} {comment}"))
            }
        }
        MSG_TYPE_MEMBERSHIP_GIFTING => {
            let details = snippet.membership_gifting_details.as_ref();
            let count = details.and_then(|d| d.gift_memberships_count).unwrap_or(1);
            Some(format!("[Gifted {count} membership(s)]"))
        }
        MSG_TYPE_GIFT_MEMBERSHIP_RECEIVED => snippet
            .display_message
            .clone()
            .or_else(|| Some("[Received a gifted membership]".to_string())),
        MSG_TYPE_GIFT => {
            let details = snippet.gift_details.as_ref();
            let name = details
                .and_then(|d| d.gift_name.as_deref().or(d.alt_text.as_deref()))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Gift");
            let combo = details.and_then(|d| d.combo_count).unwrap_or(1);
            if combo > 1 {
                Some(format!("[Gift {name} x{combo}]"))
            } else {
                Some(format!("[Gift {name}]"))
            }
        }
        _ => snippet.display_message.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_decodes_request_with_official_field_numbers() {
        let req = LiveChatMessageListRequest {
            live_chat_id: Some("Cg0KC123".to_string()),
            hl: None,
            profile_image_size: None,
            max_results: Some(200),
            page_token: Some("tok-1".to_string()),
            part: vec!["id".into(), "snippet".into(), "authorDetails".into()],
        };
        let bytes = req.encode_to_vec();
        let decoded = LiveChatMessageListRequest::decode(bytes.as_slice()).unwrap();
        assert_eq!(decoded, req);
    }

    #[test]
    fn converts_text_and_super_chat_messages_to_incoming() {
        let text_msg = LiveChatMessage {
            id: Some("yt-msg-1".to_string()),
            snippet: Some(LiveChatMessageSnippet {
                r#type: Some(MSG_TYPE_TEXT),
                published_at: Some("2026-12-11T10:00:00Z".to_string()),
                display_message: Some("hello from grpc".to_string()),
                has_display_content: Some(true),
                text_message_details: Some(LiveChatTextMessageDetails {
                    message_text: Some("hello from grpc".to_string()),
                }),
                ..Default::default()
            }),
            author_details: Some(LiveChatMessageAuthorDetails {
                channel_id: Some("UC123456".to_string()),
                display_name: Some("Alice".to_string()),
                profile_image_url: Some("https://example.com/a.jpg".to_string()),
                ..Default::default()
            }),
        };

        let incoming = live_chat_message_to_incoming(text_msg).expect("should convert");
        assert_eq!(incoming.source, Source::YouTube);
        assert_eq!(incoming.external_id, "yt-msg-1");
        assert_eq!(incoming.author, "Alice");
        assert_eq!(incoming.user_id.as_deref(), Some("UC123456"));
        assert_eq!(incoming.text, "hello from grpc");
        assert_eq!(
            incoming.avatar_url.as_deref(),
            Some("https://example.com/a.jpg")
        );
        assert_eq!(incoming.sent_at.as_deref(), Some("2026-12-11T10:00:00Z"));

        let super_chat = LiveChatMessage {
            id: Some("yt-sc-1".to_string()),
            snippet: Some(LiveChatMessageSnippet {
                r#type: Some(MSG_TYPE_SUPER_CHAT),
                has_display_content: Some(true),
                super_chat_details: Some(LiveChatSuperChatDetails {
                    amount_display_string: Some("$5.00".to_string()),
                    user_comment: Some("Great stream!".to_string()),
                }),
                ..Default::default()
            }),
            author_details: Some(LiveChatMessageAuthorDetails {
                display_name: Some("Bob".to_string()),
                ..Default::default()
            }),
        };

        let incoming = live_chat_message_to_incoming(super_chat).expect("should convert");
        assert_eq!(incoming.text, "[Super Chat $5.00] Great stream!");
    }

    #[test]
    fn skips_silent_and_tombstone_events() {
        let tombstone = LiveChatMessage {
            id: Some("yt-tomb-1".to_string()),
            snippet: Some(LiveChatMessageSnippet {
                r#type: Some(MSG_TYPE_TOMBSTONE),
                has_display_content: Some(false),
                ..Default::default()
            }),
            author_details: None,
        };
        assert!(live_chat_message_to_incoming(tombstone).is_none());
    }

    #[test]
    fn classifies_quota_and_auth_grpc_errors_for_web_fallback() {
        assert!(should_fallback_on_status(
            &tonic::Status::resource_exhausted("quotaExceeded")
        ));
        assert!(should_fallback_on_status(&tonic::Status::unauthenticated(
            "invalid token"
        )));
        assert!(should_fallback_on_status(
            &tonic::Status::permission_denied("forbidden")
        ));
        assert!(!should_fallback_on_status(&tonic::Status::unavailable(
            "transient"
        )));
        assert!(!should_fallback_on_status(&tonic::Status::not_found(
            "chat not found"
        )));
    }
}
