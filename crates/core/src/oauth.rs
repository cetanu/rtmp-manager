//! Generic OAuth 2.0 / 2.1 authorization, PKCE, token storage, and refresh management.

use crate::config::TargetPlatformKind;
use crate::util::now_unix_secs;
use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use parking_lot::Mutex;
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

const PENDING_FLOW_TTL: Duration = Duration::from_secs(10 * 60);
const REFRESH_LEEWAY_SECS: i64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OAuthTokenAuthMethod {
    /// Send `client_id` and `client_secret` in the form body (Twitch, YouTube, Kick).
    FormBody,
    /// Send `client_id` and `client_secret` via HTTP Basic Auth header (X OAuth 2.0).
    BasicHeader,
}

#[derive(Debug, Clone, Copy)]
pub struct OAuthProviderConfig {
    pub authorize_url: &'static str,
    pub token_url: &'static str,
    pub scopes: &'static [&'static str],
    pub use_pkce: bool,
    pub token_auth: OAuthTokenAuthMethod,
    pub extra_auth_params: &'static [(&'static str, &'static str)],
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct OAuthAccount {
    pub account_id: String,
    pub account_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OAuthConnectionStatus {
    pub target_id: String,
    pub platform: String,
    pub connected: bool,
    pub account_id: String,
    pub account_name: String,
    pub scopes: String,
    pub expires_at: i64,
}

#[derive(Debug, Clone)]
pub struct ValidToken {
    pub access_token: String,
    pub account_id: String,
    pub account_name: String,
}

#[derive(Debug, Clone)]
pub struct TokenSet {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: i64,
    pub scopes: String,
}

#[derive(Debug, Clone)]
pub struct PendingOAuthFlow {
    pub target_id: String,
    pub platform: TargetPlatformKind,
    pub code_verifier: Option<String>,
    pub redirect_uri: String,
    created_at: Instant,
}

#[derive(Debug, Clone, toasty::Model)]
#[table = "oauth_tokens"]
pub(crate) struct StoredOAuthToken {
    #[key]
    pub(crate) target_id: String,
    pub(crate) platform: String,
    pub(crate) access_token: String,
    pub(crate) refresh_token: String,
    pub(crate) expires_at: i64,
    pub(crate) scopes: String,
    pub(crate) account_id: String,
    pub(crate) account_name: String,
    pub(crate) updated_at: i64,
}

impl From<&StoredOAuthToken> for OAuthConnectionStatus {
    fn from(record: &StoredOAuthToken) -> Self {
        Self {
            target_id: record.target_id.clone(),
            platform: record.platform.clone(),
            connected: !record.access_token.is_empty(),
            account_id: record.account_id.clone(),
            account_name: record.account_name.clone(),
            scopes: record.scopes.clone(),
            expires_at: record.expires_at,
        }
    }
}

#[derive(Debug, Deserialize)]
struct OAuthTokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
    #[serde(default)]
    scope: Option<OAuthScopeValue>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum OAuthScopeValue {
    String(String),
    List(Vec<String>),
}

impl OAuthScopeValue {
    fn into_string(self) -> String {
        match self {
            Self::String(s) => s,
            Self::List(list) => list.join(" "),
        }
    }
}

#[derive(Debug, Deserialize)]
struct OAuthErrorResponse {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

/// Explicit validity classification for a stored OAuth token, centralizing
/// the `expires_at == 0` (non-expiring) and empty `refresh_token` sentinels.
enum TokenValidity {
    Valid,
    NeedsRefresh { refresh_token: String },
    ExpiredUnrefreshable,
}

fn classify_token_validity(record: &StoredOAuthToken, now_unix_secs: i64) -> TokenValidity {
    if record.expires_at == 0 || record.expires_at > now_unix_secs + REFRESH_LEEWAY_SECS {
        TokenValidity::Valid
    } else if record.refresh_token.trim().is_empty() {
        TokenValidity::ExpiredUnrefreshable
    } else {
        TokenValidity::NeedsRefresh {
            refresh_token: record.refresh_token.clone(),
        }
    }
}

/// Manages OAuth 2.0/2.1 flows, encrypted-ready token storage, and automatic refresh.
#[derive(Clone)]
pub struct OAuthManager {
    database: toasty::Db,
    http_client: Client,
    pending: Arc<Mutex<HashMap<String, PendingOAuthFlow>>>,
    refresh_locks: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
}

impl OAuthManager {
    pub fn new(database: toasty::Db, http_client: Client) -> Self {
        Self {
            database,
            http_client,
            pending: Arc::new(Mutex::new(HashMap::new())),
            refresh_locks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Starts an OAuth authorization code flow and returns the provider authorization URL.
    pub fn start_authorization(
        &self,
        target_id: &str,
        platform: TargetPlatformKind,
        provider: &OAuthProviderConfig,
        client_id: &str,
        redirect_uri: &str,
    ) -> Result<String> {
        let state = random_urlsafe_token(32)?;
        let (code_verifier, code_challenge) = if provider.use_pkce {
            let verifier = random_urlsafe_token(32)?;
            let challenge = pkce_s256_challenge(&verifier);
            (Some(verifier), Some(challenge))
        } else {
            (None, None)
        };

        let mut url =
            Url::parse(provider.authorize_url).context("Invalid OAuth provider authorize URL")?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("response_type", "code");
            query.append_pair("client_id", client_id);
            query.append_pair("redirect_uri", redirect_uri);
            if !provider.scopes.is_empty() {
                query.append_pair("scope", &provider.scopes.join(" "));
            }
            query.append_pair("state", &state);
            if let Some(challenge) = code_challenge.as_deref() {
                query.append_pair("code_challenge", challenge);
                query.append_pair("code_challenge_method", "S256");
            }
            for (key, value) in provider.extra_auth_params {
                query.append_pair(key, value);
            }
        }

        // Encode query spaces as `%20` (RFC 3986) rather than `+` (form-urlencoded),
        // because strict OAuth 2.1 providers like Kick do not treat `+` as a scope delimiter.
        if let Some(encoded_query) = url.query().map(|q| q.replace('+', "%20")) {
            url.set_query(Some(&encoded_query));
        }

        let mut pending = self.pending.lock();
        purge_expired(&mut pending);
        pending.insert(
            state,
            PendingOAuthFlow {
                target_id: target_id.to_string(),
                platform,
                code_verifier,
                redirect_uri: redirect_uri.to_string(),
                created_at: Instant::now(),
            },
        );

        Ok(url.into())
    }

    /// Consumes and validates a pending OAuth state token.
    pub fn take_pending_flow(&self, state: &str) -> Result<PendingOAuthFlow> {
        let mut pending = self.pending.lock();
        purge_expired(&mut pending);
        pending
            .remove(state)
            .context("OAuth state is invalid or has expired; please start the connection again")
    }

    /// Exchanges an authorization code for access and refresh tokens.
    pub async fn exchange_code(
        &self,
        flow: &PendingOAuthFlow,
        provider: &OAuthProviderConfig,
        client_id: &str,
        client_secret: &str,
        code: &str,
    ) -> Result<TokenSet> {
        let mut params = vec![
            ("grant_type", "authorization_code".to_string()),
            ("code", code.to_string()),
            ("redirect_uri", flow.redirect_uri.clone()),
        ];
        if let Some(verifier) = &flow.code_verifier {
            params.push(("code_verifier", verifier.clone()));
        }
        self.request_token(provider, client_id, client_secret, params)
            .await
    }

    /// Persists an OAuth token set and resolved account identity for a target.
    pub async fn save_token(
        &self,
        target_id: &str,
        platform: TargetPlatformKind,
        tokens: &TokenSet,
        account: &OAuthAccount,
    ) -> Result<OAuthConnectionStatus> {
        let mut db = self.database.clone();
        let now = now_unix_secs() as i64;
        let platform_str = platform.as_str().to_string();
        let refresh = tokens.refresh_token.clone().unwrap_or_default();

        if let Some(mut existing) =
            StoredOAuthToken::filter(StoredOAuthToken::fields().target_id().eq(target_id))
                .first()
                .exec(&mut db)
                .await?
        {
            let refresh_to_store = if refresh.is_empty() {
                existing.refresh_token.clone()
            } else {
                refresh
            };
            existing
                .update()
                .platform(platform_str.clone())
                .access_token(tokens.access_token.clone())
                .refresh_token(refresh_to_store)
                .expires_at(tokens.expires_at)
                .scopes(tokens.scopes.clone())
                .account_id(account.account_id.clone())
                .account_name(account.account_name.clone())
                .updated_at(now)
                .exec(&mut db)
                .await?;
        } else {
            toasty::create!(StoredOAuthToken {
                target_id: target_id.to_string(),
                platform: platform_str.clone(),
                access_token: tokens.access_token.clone(),
                refresh_token: refresh,
                expires_at: tokens.expires_at,
                scopes: tokens.scopes.clone(),
                account_id: account.account_id.clone(),
                account_name: account.account_name.clone(),
                updated_at: now,
            })
            .exec(&mut db)
            .await?;
        }

        Ok(OAuthConnectionStatus {
            target_id: target_id.to_string(),
            platform: platform_str,
            connected: true,
            account_id: account.account_id.clone(),
            account_name: account.account_name.clone(),
            scopes: tokens.scopes.clone(),
            expires_at: tokens.expires_at,
        })
    }

    /// Returns the non-secret OAuth connection status for a target.
    pub async fn get_status(&self, target_id: &str) -> Result<Option<OAuthConnectionStatus>> {
        let mut db = self.database.clone();
        let record = StoredOAuthToken::filter(StoredOAuthToken::fields().target_id().eq(target_id))
            .first()
            .exec(&mut db)
            .await?;
        Ok(record.as_ref().map(OAuthConnectionStatus::from))
    }

    /// Returns all stored OAuth connection statuses keyed by `target_id`.
    pub async fn list_statuses(&self) -> Result<HashMap<String, OAuthConnectionStatus>> {
        let mut db = self.database.clone();
        let records = StoredOAuthToken::all().exec(&mut db).await?;
        Ok(records
            .iter()
            .map(|r| (r.target_id.clone(), OAuthConnectionStatus::from(r)))
            .collect())
    }

    /// Removes stored OAuth tokens for a target.
    pub async fn disconnect(&self, target_id: &str) -> Result<()> {
        let mut db = self.database.clone();
        if let Some(record) =
            StoredOAuthToken::filter(StoredOAuthToken::fields().target_id().eq(target_id))
                .first()
                .exec(&mut db)
                .await?
        {
            record.delete().exec(&mut db).await?;
        }
        self.refresh_locks.lock().remove(target_id);
        Ok(())
    }

    /// Returns a valid access token for `target_id`, refreshing automatically if expired or near expiry.
    pub async fn valid_access_token(
        &self,
        target_id: &str,
        provider: &OAuthProviderConfig,
        client_id: &str,
        client_secret: &str,
    ) -> Result<ValidToken> {
        let record = self
            .load_token(target_id)
            .await?
            .with_context(|| format!("Target '{target_id}' is not connected via OAuth"))?;

        if matches!(
            classify_token_validity(&record, now_unix_secs() as i64),
            TokenValidity::Valid
        ) {
            return Ok(ValidToken {
                access_token: record.access_token,
                account_id: record.account_id,
                account_name: record.account_name,
            });
        }

        let lock = self.refresh_lock_for(target_id);
        let _guard = lock.lock().await;

        // Re-check after acquiring the lock in case a concurrent caller already refreshed.
        let mut record = self
            .load_token(target_id)
            .await?
            .with_context(|| format!("Target '{target_id}' is not connected via OAuth"))?;
        let refresh_token = match classify_token_validity(&record, now_unix_secs() as i64) {
            TokenValidity::Valid => {
                return Ok(ValidToken {
                    access_token: record.access_token,
                    account_id: record.account_id,
                    account_name: record.account_name,
                });
            }
            TokenValidity::ExpiredUnrefreshable => {
                bail!(
                    "OAuth token for target '{target_id}' has expired and no refresh token is stored; please reconnect"
                );
            }
            TokenValidity::NeedsRefresh { refresh_token } => refresh_token,
        };

        let params = vec![
            ("grant_type", "refresh_token".to_string()),
            ("refresh_token", refresh_token),
        ];
        let refreshed = self
            .request_token(provider, client_id, client_secret, params)
            .await
            .context("Failed to refresh OAuth access token")?;

        let new_refresh = refreshed
            .refresh_token
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| record.refresh_token.clone());
        let new_scopes = if refreshed.scopes.is_empty() {
            record.scopes.clone()
        } else {
            refreshed.scopes.clone()
        };

        let mut db = self.database.clone();
        let updated_at = now_unix_secs() as i64;
        record
            .update()
            .access_token(refreshed.access_token.clone())
            .refresh_token(new_refresh)
            .expires_at(refreshed.expires_at)
            .scopes(new_scopes)
            .updated_at(updated_at)
            .exec(&mut db)
            .await?;

        Ok(ValidToken {
            access_token: refreshed.access_token,
            account_id: record.account_id,
            account_name: record.account_name,
        })
    }

    async fn load_token(&self, target_id: &str) -> Result<Option<StoredOAuthToken>> {
        let mut db = self.database.clone();
        Ok(
            StoredOAuthToken::filter(StoredOAuthToken::fields().target_id().eq(target_id))
                .first()
                .exec(&mut db)
                .await?,
        )
    }

    fn refresh_lock_for(&self, target_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.refresh_locks.lock();
        locks
            .entry(target_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    async fn request_token(
        &self,
        provider: &OAuthProviderConfig,
        client_id: &str,
        client_secret: &str,
        mut params: Vec<(&str, String)>,
    ) -> Result<TokenSet> {
        let mut request = self.http_client.post(provider.token_url);
        match provider.token_auth {
            OAuthTokenAuthMethod::FormBody => {
                params.push(("client_id", client_id.to_string()));
                params.push(("client_secret", client_secret.to_string()));
            }
            OAuthTokenAuthMethod::BasicHeader => {
                request = request.basic_auth(client_id, Some(client_secret));
            }
        }

        let response = request
            .form(&params)
            .send()
            .await
            .context("Failed to contact OAuth token endpoint")?;
        let status = response.status();
        let body = response
            .bytes()
            .await
            .context("Failed to read OAuth token response")?;
        if !status.is_success() {
            let detail = serde_json::from_slice::<OAuthErrorResponse>(&body)
                .ok()
                .and_then(|err| err.error_description.or(err.message).or(err.error))
                .filter(|msg| !msg.trim().is_empty())
                .unwrap_or_else(|| format!("HTTP {status}"));
            bail!("OAuth token request failed: {detail}");
        }

        let parsed: OAuthTokenResponse =
            serde_json::from_slice(&body).context("Invalid OAuth token response JSON")?;
        if parsed.access_token.trim().is_empty() {
            bail!("OAuth provider returned an empty access token");
        }

        let expires_at = parsed
            .expires_in
            .filter(|secs| *secs > 0)
            .map(|secs| now_unix_secs() as i64 + secs)
            .unwrap_or(0);
        let scopes = parsed
            .scope
            .map(OAuthScopeValue::into_string)
            .unwrap_or_default();

        Ok(TokenSet {
            access_token: parsed.access_token,
            refresh_token: parsed.refresh_token,
            expires_at,
            scopes,
        })
    }
}

fn purge_expired(pending: &mut HashMap<String, PendingOAuthFlow>) {
    let now = Instant::now();
    pending.retain(|_, flow| now.saturating_duration_since(flow.created_at) < PENDING_FLOW_TTL);
}

fn random_urlsafe_token(num_bytes: usize) -> Result<String> {
    let mut bytes = vec![0_u8; num_bytes];
    aws_lc_rs::rand::fill(&mut bytes).map_err(|_| anyhow::anyhow!("CSPRNG failure"))?;
    Ok(URL_SAFE_NO_PAD.encode(&bytes))
}

pub(crate) fn pkce_s256_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_s256_matches_rfc7636_test_vector() {
        // RFC 7636 Appendix B test vector
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            pkce_s256_challenge(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[tokio::test]
    async fn oauth_manager_pkce_state_and_token_persistence() {
        let dir = std::env::temp_dir().join(format!(
            "rtmp-oauth-test-{}-{}",
            std::process::id(),
            crate::util::now_unix_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = crate::db::connect(&dir.join("oauth.sqlite3"))
            .await
            .unwrap();
        crate::db::run_migrations(&db).await.unwrap();

        let manager = OAuthManager::new(db, Client::new());
        let provider = crate::platforms::platform_client(TargetPlatformKind::Kick)
            .unwrap()
            .oauth_provider();
        let auth_url = manager
            .start_authorization(
                "target-kick-1",
                TargetPlatformKind::Kick,
                &provider,
                "kick-cid",
                "https://stream.example.com/api/oauth/callback",
            )
            .unwrap();
        assert!(
            auth_url.contains("scope=user%3Aread%20channel%3Aread%20channel%3Awrite"),
            "OAuth scope spaces should be percent-encoded as %20: {auth_url}"
        );
        let parsed = Url::parse(&auth_url).unwrap();
        let params: HashMap<String, String> = parsed.query_pairs().into_owned().collect();
        assert_eq!(
            params.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        let state = params.get("state").unwrap().clone();

        let flow = manager.take_pending_flow(&state).unwrap();
        assert_eq!(flow.target_id, "target-kick-1");
        assert!(flow.code_verifier.is_some());
        // State is single-use.
        assert!(manager.take_pending_flow(&state).is_err());

        let saved = manager
            .save_token(
                "target-kick-1",
                TargetPlatformKind::Kick,
                &TokenSet {
                    access_token: "tok-abc".into(),
                    refresh_token: Some("ref-xyz".into()),
                    expires_at: now_unix_secs() as i64 + 3600,
                    scopes: "channel:write".into(),
                },
                &OAuthAccount {
                    account_id: "42".into(),
                    account_name: "streamer".into(),
                },
            )
            .await
            .unwrap();
        assert!(saved.connected);
        assert_eq!(saved.account_name, "streamer");

        let fetched = manager.get_status("target-kick-1").await.unwrap().unwrap();
        assert_eq!(fetched, saved);

        let valid = manager
            .valid_access_token("target-kick-1", &provider, "kick-cid", "kick-csec")
            .await
            .unwrap();
        assert_eq!(valid.access_token, "tok-abc");
        assert_eq!(valid.account_id, "42");

        manager.disconnect("target-kick-1").await.unwrap();
        assert!(manager.get_status("target-kick-1").await.unwrap().is_none());

        std::fs::remove_dir_all(dir).unwrap();
    }
}
