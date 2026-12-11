use crate::config::{TargetConfig, TargetPlatform, TargetPlatformKind};
use crate::oauth::{OAuthAccount, OAuthProviderConfig, OAuthTokenAuthMethod, ValidToken};
use crate::platforms::{BoxFuture, StreamCategory, StreamInfoUpdate, StreamPlatform};
use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde::{Deserialize, Serialize};

const GOOGLE_AUTHORIZE_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const YOUTUBE_CHANNELS_URL: &str = "https://youtube.googleapis.com/youtube/v3/channels";
const YOUTUBE_BROADCASTS_URL: &str = "https://youtube.googleapis.com/youtube/v3/liveBroadcasts";
const YOUTUBE_VIDEOS_URL: &str = "https://youtube.googleapis.com/youtube/v3/videos";
const YOUTUBE_CATEGORIES_URL: &str = "https://youtube.googleapis.com/youtube/v3/videoCategories";

pub struct YouTubePlatform;

#[derive(Deserialize)]
struct YouTubeList<T> {
    #[serde(default = "Vec::new")]
    items: Vec<T>,
}

#[derive(Deserialize)]
struct YouTubeChannelItem {
    id: String,
    snippet: YouTubeChannelSnippet,
}

#[derive(Deserialize)]
struct YouTubeChannelSnippet {
    title: String,
}

#[derive(Deserialize)]
struct YouTubeBroadcastItem {
    id: String,
}

#[derive(Deserialize)]
struct YouTubeCategoryItem {
    id: String,
    snippet: YouTubeCategorySnippet,
}

#[derive(Deserialize)]
struct YouTubeCategorySnippet {
    title: String,
    #[serde(default)]
    assignable: bool,
}

#[derive(Deserialize)]
struct YouTubeVideoItem {
    id: String,
    snippet: YouTubeVideoSnippet,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct YouTubeVideoSnippet {
    title: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    category_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tags: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    default_language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    default_audio_language: Option<String>,
}

#[derive(Serialize)]
struct YouTubeVideoUpdateRequest {
    id: String,
    snippet: YouTubeVideoSnippet,
}

#[derive(Deserialize)]
struct GoogleErrorEnvelope {
    error: Option<GoogleErrorBody>,
}

#[derive(Deserialize)]
struct GoogleErrorBody {
    message: Option<String>,
}

impl StreamPlatform for YouTubePlatform {
    fn kind(&self) -> TargetPlatformKind {
        TargetPlatformKind::YouTube
    }

    fn oauth_provider(&self) -> OAuthProviderConfig {
        OAuthProviderConfig {
            authorize_url: GOOGLE_AUTHORIZE_URL,
            token_url: GOOGLE_TOKEN_URL,
            scopes: &["https://www.googleapis.com/auth/youtube"],
            use_pkce: false,
            token_auth: OAuthTokenAuthMethod::FormBody,
            extra_auth_params: &[("access_type", "offline"), ("prompt", "consent")],
        }
    }

    fn fetch_account_identity<'a>(
        &'a self,
        http: &'a Client,
        access_token: &'a str,
        _client_id: &'a str,
    ) -> BoxFuture<'a, Result<OAuthAccount>> {
        Box::pin(async move {
            let response = http
                .get(YOUTUBE_CHANNELS_URL)
                .bearer_auth(access_token)
                .query(&[("part", "snippet"), ("mine", "true")])
                .send()
                .await
                .context("Failed to fetch YouTube channel identity")?;
            let body = check_youtube_response(response, "fetch YouTube channel").await?;
            let parsed: YouTubeList<YouTubeChannelItem> =
                serde_json::from_slice(&body).context("Invalid YouTube channels response")?;
            let channel = parsed
                .items
                .into_iter()
                .next()
                .context("No YouTube channel found for the authorized Google account")?;
            Ok(OAuthAccount {
                account_id: channel.id,
                account_name: channel.snippet.title,
            })
        })
    }

    fn search_categories<'a>(
        &'a self,
        http: &'a Client,
        access_token: &'a str,
        _client_id: &'a str,
        query: &'a str,
    ) -> BoxFuture<'a, Result<Vec<StreamCategory>>> {
        Box::pin(async move {
            let response = http
                .get(YOUTUBE_CATEGORIES_URL)
                .bearer_auth(access_token)
                .query(&[("part", "snippet"), ("regionCode", "US")])
                .send()
                .await
                .context("Failed to fetch YouTube video categories")?;
            let body = check_youtube_response(response, "fetch YouTube video categories").await?;
            let parsed: YouTubeList<YouTubeCategoryItem> =
                serde_json::from_slice(&body).context("Invalid YouTube categories response")?;
            let needle = query.trim().to_ascii_lowercase();
            Ok(parsed
                .items
                .into_iter()
                .filter(|c| c.snippet.assignable)
                .filter(|c| {
                    needle.is_empty() || c.snippet.title.to_ascii_lowercase().contains(&needle)
                })
                .map(|c| StreamCategory {
                    id: c.id,
                    name: c.snippet.title,
                })
                .collect())
        })
    }

    fn update_stream_info<'a>(
        &'a self,
        http: &'a Client,
        token: &'a ValidToken,
        _client_id: &'a str,
        target: &'a TargetConfig,
        update: &'a StreamInfoUpdate,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            let title = update
                .title
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty());
            let category_id = update
                .category_id
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty());
            if title.is_none() && category_id.is_none() {
                bail!("Provide a title or category to update on YouTube");
            }

            let video_id = resolve_broadcast_id(http, &token.access_token, target).await?;

            // Fetch existing snippet first so PUT /videos preserves description, tags, and languages.
            let get_resp = http
                .get(YOUTUBE_VIDEOS_URL)
                .bearer_auth(&token.access_token)
                .query(&[("part", "snippet"), ("id", video_id.as_str())])
                .send()
                .await
                .context("Failed to fetch YouTube broadcast video metadata")?;
            let get_body =
                check_youtube_response(get_resp, "fetch YouTube broadcast metadata").await?;
            let list: YouTubeList<YouTubeVideoItem> =
                serde_json::from_slice(&get_body).context("Invalid YouTube video response")?;
            let mut video = list
                .items
                .into_iter()
                .next()
                .with_context(|| format!("YouTube broadcast '{video_id}' was not found"))?;

            if let Some(new_title) = title {
                video.snippet.title = new_title.to_string();
            }
            if let Some(new_category) = category_id {
                video.snippet.category_id = new_category.to_string();
            }
            if video.snippet.category_id.trim().is_empty() {
                // Default to "Gaming" (20) or "People & Blogs" (22) only if YouTube requires categoryId.
                video.snippet.category_id = "22".to_string();
            }

            let put_resp = http
                .put(YOUTUBE_VIDEOS_URL)
                .bearer_auth(&token.access_token)
                .query(&[("part", "snippet")])
                .json(&YouTubeVideoUpdateRequest {
                    id: video.id.clone(),
                    snippet: video.snippet,
                })
                .send()
                .await
                .context("Failed to update YouTube broadcast metadata")?;
            let _ = check_youtube_response(put_resp, "update YouTube broadcast metadata").await?;

            Ok(format!("Updated YouTube broadcast {video_id}"))
        })
    }
}

async fn resolve_broadcast_id(
    http: &Client,
    access_token: &str,
    target: &TargetConfig,
) -> Result<String> {
    for status in ["active", "upcoming"] {
        let resp = http
            .get(YOUTUBE_BROADCASTS_URL)
            .bearer_auth(access_token)
            .query(&[
                ("part", "id"),
                ("mine", "true"),
                ("broadcastStatus", status),
                ("maxResults", "1"),
            ])
            .send()
            .await
            .context("Failed to query YouTube live broadcasts")?;
        if resp.status().is_success()
            && let Ok(body) = resp.bytes().await
            && let Ok(list) = serde_json::from_slice::<YouTubeList<YouTubeBroadcastItem>>(&body)
            && let Some(item) = list.items.into_iter().next()
        {
            return Ok(item.id);
        }
    }

    if let TargetPlatform::YouTube {
        video_id: Some(video_id),
        ..
    } = &target.platform
        && !video_id.trim().is_empty()
    {
        return Ok(video_id.trim().to_string());
    }

    bail!("No active or upcoming YouTube live broadcast found (and no video ID is configured)")
}

async fn check_youtube_response(response: reqwest::Response, action: &str) -> Result<bytes::Bytes> {
    let status = response.status();
    let body = response
        .bytes()
        .await
        .with_context(|| format!("Failed to read YouTube response while trying to {action}"))?;
    if !status.is_success() {
        let detail = serde_json::from_slice::<GoogleErrorEnvelope>(&body)
            .ok()
            .and_then(|e| e.error)
            .and_then(|e| e.message)
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| format!("HTTP {status}"));
        bail!("YouTube API failed to {action}: {detail}");
    }
    Ok(body)
}
