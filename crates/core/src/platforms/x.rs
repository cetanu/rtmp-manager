use crate::config::{TargetConfig, TargetPlatformKind};
use crate::oauth::{OAuthAccount, OAuthProviderConfig, OAuthTokenAuthMethod, ValidToken};
use crate::platforms::{BoxFuture, StreamCategory, StreamInfoUpdate, StreamPlatform};
use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde::{Deserialize, Serialize};

const X_AUTHORIZE_URL: &str = "https://x.com/i/oauth2/authorize";
const X_TOKEN_URL: &str = "https://api.x.com/2/oauth2/token";
const X_USERS_ME_URL: &str = "https://api.x.com/2/users/me";
const X_BROADCASTS_URL: &str = "https://api.x.com/2/broadcasts";

pub struct XPlatform;

#[derive(Deserialize)]
struct XDataEnvelope<T> {
    data: T,
}

#[derive(Deserialize)]
struct XUser {
    id: String,
    username: String,
}

#[derive(Deserialize)]
struct XBroadcast {
    id: String,
}

#[derive(Deserialize)]
struct XError {
    #[serde(default)]
    detail: Option<String>,
    #[serde(default)]
    title: Option<String>,
}

#[derive(Serialize)]
struct UpdateXBroadcastRequest<'a> {
    title: &'a str,
}

impl StreamPlatform for XPlatform {
    fn kind(&self) -> TargetPlatformKind {
        TargetPlatformKind::X
    }

    fn oauth_provider(&self) -> OAuthProviderConfig {
        OAuthProviderConfig {
            authorize_url: X_AUTHORIZE_URL,
            token_url: X_TOKEN_URL,
            scopes: &[
                "broadcast.read",
                "broadcast.write",
                "users.read",
                "offline.access",
            ],
            use_pkce: true,
            token_auth: OAuthTokenAuthMethod::BasicHeader,
            extra_auth_params: &[],
        }
    }

    fn supports_categories(&self) -> bool {
        false
    }

    fn fetch_account_identity<'a>(
        &'a self,
        http: &'a Client,
        access_token: &'a str,
        _client_id: &'a str,
    ) -> BoxFuture<'a, Result<OAuthAccount>> {
        Box::pin(async move {
            let response = http
                .get(X_USERS_ME_URL)
                .bearer_auth(access_token)
                .send()
                .await
                .context("Failed to fetch X user profile")?;
            let body = check_x_response(response, "fetch X user profile").await?;
            let parsed: XDataEnvelope<XUser> =
                serde_json::from_slice(&body).context("Invalid X user profile response")?;
            Ok(OAuthAccount {
                account_id: parsed.data.id,
                account_name: format!("@{}", parsed.data.username),
            })
        })
    }

    fn search_categories<'a>(
        &'a self,
        _http: &'a Client,
        _access_token: &'a str,
        _client_id: &'a str,
        _query: &'a str,
    ) -> BoxFuture<'a, Result<Vec<StreamCategory>>> {
        Box::pin(async move { Ok(Vec::new()) })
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
            let Some(title) = update
                .title
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
            else {
                bail!("Provide a title to update on X");
            };

            let list_resp = http
                .get(X_BROADCASTS_URL)
                .bearer_auth(&token.access_token)
                .query(&[("mine", "true")])
                .send()
                .await
                .context("Failed to list X broadcasts")?;
            let list_body = check_x_response(list_resp, "list X broadcasts").await?;
            let list: XDataEnvelope<Vec<XBroadcast>> =
                serde_json::from_slice(&list_body).context("Invalid X broadcasts response")?;
            let broadcast = list
                .data
                .into_iter()
                .next()
                .context("No active or scheduled X broadcast found")?;

            let put_resp = http
                .put(format!("{X_BROADCASTS_URL}/{}", broadcast.id))
                .bearer_auth(&token.access_token)
                .json(&UpdateXBroadcastRequest { title })
                .send()
                .await
                .context("Failed to update X broadcast title")?;
            let _ = check_x_response(put_resp, "update X broadcast title").await?;
            Ok(format!("Updated X broadcast {}", broadcast.id))
        })
    }
}

async fn check_x_response(response: reqwest::Response, action: &str) -> Result<bytes::Bytes> {
    let status = response.status();
    let body = response
        .bytes()
        .await
        .with_context(|| format!("Failed to read X response while trying to {action}"))?;
    if !status.is_success() {
        let detail = serde_json::from_slice::<XError>(&body)
            .ok()
            .and_then(|e| e.detail.or(e.title))
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| format!("HTTP {status}"));
        bail!("X API failed to {action}: {detail}");
    }
    Ok(body)
}
