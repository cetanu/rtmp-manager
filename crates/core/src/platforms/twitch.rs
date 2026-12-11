use crate::config::{TargetConfig, TargetPlatformKind};
use crate::oauth::{OAuthAccount, OAuthProviderConfig, OAuthTokenAuthMethod, ValidToken};
use crate::platforms::{BoxFuture, StreamCategory, StreamInfoUpdate, StreamPlatform};
use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde::{Deserialize, Serialize};

const TWITCH_AUTHORIZE_URL: &str = "https://id.twitch.tv/oauth2/authorize";
const TWITCH_TOKEN_URL: &str = "https://id.twitch.tv/oauth2/token";
const TWITCH_USERS_URL: &str = "https://api.twitch.tv/helix/users";
const TWITCH_CHANNELS_URL: &str = "https://api.twitch.tv/helix/channels";
const TWITCH_SEARCH_CATEGORIES_URL: &str = "https://api.twitch.tv/helix/search/categories";

pub struct TwitchPlatform;

#[derive(Deserialize)]
struct HelixList<T> {
    data: Vec<T>,
}

#[derive(Deserialize)]
struct HelixUser {
    id: String,
    login: String,
    #[serde(default)]
    display_name: String,
}

#[derive(Deserialize)]
struct HelixCategory {
    id: String,
    name: String,
}

#[derive(Deserialize)]
struct HelixError {
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Serialize)]
struct ModifyChannelRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    game_id: Option<&'a str>,
}

impl StreamPlatform for TwitchPlatform {
    fn kind(&self) -> TargetPlatformKind {
        TargetPlatformKind::Twitch
    }

    fn oauth_provider(&self) -> OAuthProviderConfig {
        OAuthProviderConfig {
            authorize_url: TWITCH_AUTHORIZE_URL,
            token_url: TWITCH_TOKEN_URL,
            scopes: &["channel:manage:broadcast"],
            use_pkce: false,
            token_auth: OAuthTokenAuthMethod::FormBody,
            extra_auth_params: &[],
        }
    }

    fn fetch_account_identity<'a>(
        &'a self,
        http: &'a Client,
        access_token: &'a str,
        client_id: &'a str,
    ) -> BoxFuture<'a, Result<OAuthAccount>> {
        Box::pin(async move {
            let response = http
                .get(TWITCH_USERS_URL)
                .bearer_auth(access_token)
                .header("Client-Id", client_id)
                .send()
                .await
                .context("Failed to fetch Twitch user profile")?;
            let body = check_twitch_response(response, "fetch Twitch user profile").await?;
            let users: HelixList<HelixUser> =
                serde_json::from_slice(&body).context("Invalid Twitch users response")?;
            let user = users
                .data
                .into_iter()
                .next()
                .context("Twitch returned no user for the authorized token")?;
            let name = if user.display_name.is_empty() {
                user.login
            } else {
                user.display_name
            };
            Ok(OAuthAccount {
                account_id: user.id,
                account_name: name,
            })
        })
    }

    fn search_categories<'a>(
        &'a self,
        http: &'a Client,
        access_token: &'a str,
        client_id: &'a str,
        query: &'a str,
    ) -> BoxFuture<'a, Result<Vec<StreamCategory>>> {
        Box::pin(async move {
            let query = query.trim();
            if query.is_empty() {
                return Ok(Vec::new());
            }
            let response = http
                .get(TWITCH_SEARCH_CATEGORIES_URL)
                .bearer_auth(access_token)
                .header("Client-Id", client_id)
                .query(&[("query", query), ("first", "20")])
                .send()
                .await
                .context("Failed to search Twitch categories")?;
            let body = check_twitch_response(response, "search Twitch categories").await?;
            let parsed: HelixList<HelixCategory> =
                serde_json::from_slice(&body).context("Invalid Twitch category search response")?;
            Ok(parsed
                .data
                .into_iter()
                .map(|c| StreamCategory {
                    id: c.id,
                    name: c.name,
                })
                .collect())
        })
    }

    fn update_stream_info<'a>(
        &'a self,
        http: &'a Client,
        token: &'a ValidToken,
        client_id: &'a str,
        _target: &'a TargetConfig,
        update: &'a StreamInfoUpdate,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            if token.account_id.trim().is_empty() {
                bail!("Twitch broadcaster ID is missing; please reconnect Twitch OAuth");
            }
            let title = update
                .title
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty());
            let game_id = update
                .category_id
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty());
            if title.is_none() && game_id.is_none() {
                bail!("Provide a title or category to update on Twitch");
            }

            let response = http
                .patch(TWITCH_CHANNELS_URL)
                .bearer_auth(&token.access_token)
                .header("Client-Id", client_id)
                .query(&[("broadcaster_id", token.account_id.as_str())])
                .json(&ModifyChannelRequest { title, game_id })
                .send()
                .await
                .context("Failed to update Twitch channel information")?;
            let _ = check_twitch_response(response, "update Twitch channel information").await?;
            Ok("Updated Twitch channel information".to_string())
        })
    }
}

async fn check_twitch_response(response: reqwest::Response, action: &str) -> Result<bytes::Bytes> {
    let status = response.status();
    let body = response
        .bytes()
        .await
        .with_context(|| format!("Failed to read Twitch response while trying to {action}"))?;
    if !status.is_success() {
        let detail = serde_json::from_slice::<HelixError>(&body)
            .ok()
            .and_then(|e| e.message.or(e.error))
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| format!("HTTP {status}"));
        bail!("Twitch API failed to {action}: {detail}");
    }
    Ok(body)
}
