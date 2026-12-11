use crate::config::{TargetConfig, TargetPlatformKind};
use crate::oauth::{OAuthAccount, OAuthProviderConfig, OAuthTokenAuthMethod, ValidToken};
use crate::platforms::{BoxFuture, StreamCategory, StreamInfoUpdate, StreamPlatform};
use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde::{Deserialize, Serialize};

const KICK_AUTHORIZE_URL: &str = "https://id.kick.com/oauth/authorize";
const KICK_TOKEN_URL: &str = "https://id.kick.com/oauth/token";
const KICK_USERS_URL: &str = "https://api.kick.com/public/v1/users";
const KICK_CHANNELS_URL: &str = "https://api.kick.com/public/v1/channels";
const KICK_CATEGORIES_URL: &str = "https://api.kick.com/public/v1/categories";

pub struct KickPlatform;

#[derive(Deserialize)]
struct KickEnvelope<T> {
    data: T,
}

#[derive(Deserialize)]
struct KickUser {
    user_id: u64,
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct KickCategory {
    id: u64,
    name: String,
}

#[derive(Deserialize)]
struct KickError {
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Serialize)]
struct UpdateKickChannelRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_title: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    category_id: Option<u64>,
}

impl StreamPlatform for KickPlatform {
    fn kind(&self) -> TargetPlatformKind {
        TargetPlatformKind::Kick
    }

    fn oauth_provider(&self) -> OAuthProviderConfig {
        OAuthProviderConfig {
            authorize_url: KICK_AUTHORIZE_URL,
            token_url: KICK_TOKEN_URL,
            scopes: &["user:read", "channel:read", "channel:write"],
            use_pkce: true,
            token_auth: OAuthTokenAuthMethod::FormBody,
            extra_auth_params: &[],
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
                .get(KICK_USERS_URL)
                .bearer_auth(access_token)
                .send()
                .await
                .context("Failed to fetch Kick user profile")?;
            let body = check_kick_response(response, "fetch Kick user profile").await?;
            let parsed: KickEnvelope<Vec<KickUser>> =
                serde_json::from_slice(&body).context("Invalid Kick users response")?;
            let user = parsed
                .data
                .into_iter()
                .next()
                .context("Kick returned no user for the authorized token")?;
            Ok(OAuthAccount {
                account_id: user.user_id.to_string(),
                account_name: user.name,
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
            let query = query.trim();
            if query.is_empty() {
                return Ok(Vec::new());
            }
            let response = http
                .get(KICK_CATEGORIES_URL)
                .bearer_auth(access_token)
                .query(&[("q", query)])
                .send()
                .await
                .context("Failed to search Kick categories")?;
            let body = check_kick_response(response, "search Kick categories").await?;
            let parsed: KickEnvelope<Vec<KickCategory>> =
                serde_json::from_slice(&body).context("Invalid Kick categories response")?;
            Ok(parsed
                .data
                .into_iter()
                .map(|c| StreamCategory {
                    id: c.id.to_string(),
                    name: c.name,
                })
                .collect())
        })
    }

    fn update_stream_info<'a>(
        &'a self,
        http: &'a Client,
        token: &'a ValidToken,
        _client_id: &'a str,
        _target: &'a TargetConfig,
        update: &'a StreamInfoUpdate,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            let stream_title = update
                .title
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty());
            let category_id = update
                .category_id
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(|id| {
                    id.parse::<u64>()
                        .with_context(|| format!("Invalid Kick category ID '{id}'"))
                })
                .transpose()?;
            if stream_title.is_none() && category_id.is_none() {
                bail!("Provide a title or category to update on Kick");
            }

            let response = http
                .patch(KICK_CHANNELS_URL)
                .bearer_auth(&token.access_token)
                .json(&UpdateKickChannelRequest {
                    stream_title,
                    category_id,
                })
                .send()
                .await
                .context("Failed to update Kick channel information")?;
            let _ = check_kick_response(response, "update Kick channel information").await?;
            Ok("Updated Kick channel information".to_string())
        })
    }
}

async fn check_kick_response(response: reqwest::Response, action: &str) -> Result<bytes::Bytes> {
    let status = response.status();
    let body = response
        .bytes()
        .await
        .with_context(|| format!("Failed to read Kick response while trying to {action}"))?;
    if !status.is_success() {
        let detail = serde_json::from_slice::<KickError>(&body)
            .ok()
            .and_then(|e| e.message.or(e.error))
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| format!("HTTP {status}"));
        bail!("Kick API failed to {action}: {detail}");
    }
    Ok(body)
}
