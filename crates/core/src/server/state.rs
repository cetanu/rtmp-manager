use crate::chat::ChatHandle;
use crate::config::ConfigHandle;
use crate::metrics::Metrics;
use crate::oauth::{OAuthConnectionStatus, OAuthManager};
use crate::platforms::{PlatformUpdateResult, StreamCategory, StreamInfoUpdate, platform_client};
use crate::server::stream_actor::StreamHandle;
use crate::telemetry::Telemetry;
use crate::webhook_audit::WebhookAudit;
use anyhow::{Context, Result, bail};
use reqwest::Client;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::watch;

pub use crate::server::preview::{StreamState, StreamStatus};

/// Unified application handle containing cloneable subsystem handles and lock-free channels.
#[derive(Clone)]
pub struct AppHandle {
    pub stream: StreamHandle,
    pub chat: ChatHandle,
    pub config: ConfigHandle,
    pub metrics: Arc<Metrics>,
    pub telemetry: Arc<Telemetry>,
    pub http_client: Client,
    pub webhook_audit: Arc<WebhookAudit>,
    pub oauth: OAuthManager,
}

impl AppHandle {
    pub async fn new(
        metrics: Arc<Metrics>,
        config_handle: ConfigHandle,
        http_client: Client,
        listen_port: u16,
    ) -> Result<Self> {
        let initial_config = config_handle.get();
        let telemetry = Telemetry::load_or_create(config_handle.database()).await?;
        let (status_tx, status_rx) = watch::channel(StreamStatus {
            state: StreamState::Offline,
        });
        let oauth = OAuthManager::new(config_handle.database().clone(), http_client.clone());
        let chat = ChatHandle::spawn_with_database_and_oauth(
            config_handle.database().clone(),
            initial_config.chat.queue_capacity,
            initial_config.chat.poll_results_seconds,
            http_client.clone(),
            Arc::clone(&metrics),
            status_rx.clone(),
            config_handle.subscribe(),
            oauth.clone(),
        )
        .await?
        .with_telemetry(Arc::clone(&telemetry));
        let stream = StreamHandle::spawn(
            listen_port,
            Arc::clone(&metrics),
            Arc::clone(&telemetry),
            &config_handle,
            chat.clone(),
            status_tx,
            status_rx,
        )
        .await?;
        telemetry.spawn_reporter(config_handle.clone(), Arc::clone(&metrics));
        let webhook_audit = Arc::new(WebhookAudit::load(config_handle.database().clone()).await?);
        let handle = Self {
            stream,
            chat,
            config: config_handle,
            metrics,
            telemetry,
            http_client,
            webhook_audit,
            oauth,
        };

        handle.apply_chat_config().await?;
        let kick_settings = handle.config.get().effective_chat_settings();
        if kick_settings.kick_webhook_enabled {
            let http_client = handle.http_client.clone();
            tokio::spawn(async move {
                if let Err(error) = crate::chat::kick::refresh_public_key(&http_client).await {
                    tracing::warn!("Failed to fetch Kick webhook public key: {error:#}");
                    return;
                }
                match crate::chat::kick::set_chat_subscription(&http_client, &kick_settings, true)
                    .await
                {
                    Ok(()) => tracing::info!("Kick chat webhook subscription is active"),
                    Err(error) => {
                        tracing::warn!(
                            "Failed to restore Kick chat webhook subscription: {error:#}"
                        )
                    }
                }
            });
        }

        Ok(handle)
    }

    /// Re-applies the latest chat configuration to the background chat ingestion workers.
    pub async fn apply_chat_config(&self) -> Result<()> {
        let chat_settings = self.config.get().effective_chat_settings();
        self.chat.apply_config(chat_settings).await
    }

    pub async fn set_queue_mode(&self, enabled: bool) -> Result<()> {
        let (config, changed, _) = self.config.set_queue_mode(enabled).await?;
        if changed {
            self.chat
                .apply_config(config.effective_chat_settings())
                .await?;
        }
        Ok(())
    }

    pub async fn set_youtube_polling(&self, enabled: bool) -> Result<()> {
        let (config, changed, _) = self.config.set_youtube_polling(enabled).await?;
        if changed {
            self.chat
                .set_youtube_polling(config.effective_chat_settings())
                .await?;
        }
        Ok(())
    }

    pub async fn set_x_webhook(&self, enabled: bool) -> Result<()> {
        let (_, changed, _) = self.config.set_x_webhook(enabled).await?;
        if changed {
            tracing::info!(enabled, "X webhook ingestion changed");
        }
        Ok(())
    }

    pub async fn set_kick_webhook(&self, enabled: bool) -> Result<()> {
        let current = self.config.get();
        let effective = current.effective_chat_settings();
        if effective.kick_webhook_enabled == enabled {
            return Ok(());
        }
        crate::chat::kick::set_chat_subscription(&self.http_client, &effective, enabled).await?;
        if enabled {
            crate::chat::kick::refresh_public_key(&self.http_client).await?;
        }
        let (_, changed, _) = self.config.set_kick_webhook(enabled).await?;
        if changed {
            tracing::info!(enabled, "Kick webhook ingestion changed");
        }
        Ok(())
    }

    /// Toggles chat ingestion (YouTube polling, Kick webhook, or X webhook) for a specific target.
    pub async fn set_target_chat_ingest(&self, target_id: &str, enabled: bool) -> Result<()> {
        let current = self.config.get();
        let target = current
            .find_target(target_id)
            .with_context(|| format!("Target '{target_id}' was not found"))?;

        match &target.platform {
            crate::config::TargetPlatform::YouTube { .. } => {
                let (config, changed, _) = self
                    .config
                    .set_target_chat_ingest(target_id, enabled)
                    .await?;
                if changed {
                    self.chat
                        .set_youtube_polling(config.effective_chat_settings())
                        .await?;
                }
                Ok(())
            }
            crate::config::TargetPlatform::Kick {
                client_id,
                client_secret,
                channel,
                webhook_enabled,
            } => {
                if *webhook_enabled == enabled {
                    return Ok(());
                }
                let mut kick_chat = current.effective_chat_settings();
                kick_chat.kick_client_id = client_id.clone();
                kick_chat.kick_client_secret = client_secret.clone();
                kick_chat.kick_channel = channel.clone();
                crate::chat::kick::set_chat_subscription(&self.http_client, &kick_chat, enabled)
                    .await?;
                if enabled {
                    crate::chat::kick::refresh_public_key(&self.http_client).await?;
                }
                let (_, changed, _) = self
                    .config
                    .set_target_chat_ingest(target_id, enabled)
                    .await?;
                if changed {
                    tracing::info!(target_id, enabled, "Kick webhook ingestion changed");
                }
                Ok(())
            }
            crate::config::TargetPlatform::X { .. } => {
                let (_, changed, _) = self
                    .config
                    .set_target_chat_ingest(target_id, enabled)
                    .await?;
                if changed {
                    tracing::info!(target_id, enabled, "X webhook ingestion changed");
                }
                Ok(())
            }
            crate::config::TargetPlatform::Generic
            | crate::config::TargetPlatform::Twitch { .. } => {
                bail!(
                    "Target '{}' does not have a chat ingest toggle",
                    target.name
                );
            }
        }
    }

    /// Starts an OAuth 2.0/2.1 authorization flow for the given target ID and returns the redirect URL.
    pub fn start_target_oauth(
        &self,
        target_id: &str,
        redirect_uri_override: Option<&str>,
    ) -> Result<String> {
        let config = self.config.get();
        let target = config
            .find_target(target_id)
            .with_context(|| format!("Target '{target_id}' was not found"))?;
        let client = platform_client(target.platform.kind()).with_context(|| {
            format!(
                "Target '{}' ({}) does not support OAuth",
                target.name,
                target.platform.kind().display_name()
            )
        })?;
        let (client_id, _) = target.platform.oauth_credentials().with_context(|| {
            format!(
                "Configure a client ID and client secret on target '{}' before connecting OAuth",
                target.name
            )
        })?;
        let redirect_uri = redirect_uri_override
            .map(str::trim)
            .filter(|uri| !uri.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| config.server.oauth_redirect_uri());
        let provider = client.oauth_provider();
        self.oauth.start_authorization(
            &target.id,
            target.platform.kind(),
            &provider,
            client_id,
            &redirect_uri,
        )
    }

    /// Completes an OAuth callback by exchanging the code, fetching account identity, and storing tokens.
    pub async fn complete_oauth_callback(
        &self,
        state: &str,
        code: &str,
    ) -> Result<OAuthConnectionStatus> {
        let flow = self.oauth.take_pending_flow(state)?;
        let config = self.config.get();
        let target = config
            .find_target(&flow.target_id)
            .with_context(|| format!("Target '{}' no longer exists", flow.target_id))?;
        if target.platform.kind() != flow.platform {
            bail!("Target platform changed while OAuth authorization was in progress");
        }
        let client =
            platform_client(flow.platform).context("Target platform does not support OAuth")?;
        let (client_id, client_secret) = target
            .platform
            .oauth_credentials()
            .context("Target OAuth client ID and client secret are no longer configured")?;
        let provider = client.oauth_provider();
        let tokens = self
            .oauth
            .exchange_code(&flow, &provider, client_id, client_secret, code)
            .await?;
        let account = client
            .fetch_account_identity(&self.http_client, &tokens.access_token, client_id)
            .await
            .unwrap_or_default();
        let status = self
            .oauth
            .save_token(&target.id, flow.platform, &tokens, &account)
            .await?;
        let chat_changed = self
            .config
            .apply_oauth_account_defaults(&target.id, &account.account_id, &account.account_name)
            .await
            .unwrap_or(false);
        if chat_changed || flow.platform == crate::config::TargetPlatformKind::YouTube {
            let _ = self.apply_chat_config().await;
        }
        Ok(status)
    }

    /// Disconnects OAuth tokens for a target.
    pub async fn disconnect_target_oauth(&self, target_id: &str) -> Result<()> {
        let is_youtube = self
            .config
            .get()
            .find_target(target_id)
            .is_some_and(|t| t.platform.kind() == crate::config::TargetPlatformKind::YouTube);
        self.oauth.disconnect(target_id).await?;
        if is_youtube {
            let _ = self.apply_chat_config().await;
        }
        Ok(())
    }

    /// Searches categories on a connected target platform.
    pub async fn search_target_categories(
        &self,
        target_id: &str,
        query: &str,
    ) -> Result<Vec<StreamCategory>> {
        let config = self.config.get();
        let target = config
            .find_target(target_id)
            .with_context(|| format!("Target '{target_id}' was not found"))?;
        let client = platform_client(target.platform.kind())
            .with_context(|| format!("Target '{}' does not support categories", target.name))?;
        if !client.supports_categories() {
            return Ok(Vec::new());
        }
        let (client_id, client_secret) = target
            .platform
            .oauth_credentials()
            .with_context(|| format!("Target '{}' is missing OAuth credentials", target.name))?;
        let provider = client.oauth_provider();
        let token = self
            .oauth
            .valid_access_token(&target.id, &provider, client_id, client_secret)
            .await?;
        client
            .search_categories(&self.http_client, &token.access_token, client_id, query)
            .await
    }

    /// Updates stream title and per-target categories concurrently across all connected targets.
    pub async fn update_stream_info(
        &self,
        title: Option<String>,
        per_target_categories: &HashMap<String, String>,
        target_ids: Option<&[String]>,
    ) -> Vec<PlatformUpdateResult> {
        let config = self.config.get();
        let statuses = self.oauth.list_statuses().await.unwrap_or_default();

        let targets: Vec<_> = config
            .targets
            .iter()
            .filter(|target| {
                let Some(client) = platform_client(target.platform.kind()) else {
                    return false;
                };
                let _ = client;
                let selected = target_ids.is_none_or(|ids| ids.iter().any(|id| id == &target.id));
                selected
                    && statuses
                        .get(&target.id)
                        .is_some_and(|status| status.connected)
            })
            .cloned()
            .collect();

        let mut tasks = Vec::with_capacity(targets.len());
        for target in targets {
            let app = self.clone();
            let title = title.clone();
            let category_id = per_target_categories.get(&target.id).cloned();
            tasks.push(tokio::spawn(async move {
                let kind = target.platform.kind();
                let result = async {
                    let client = platform_client(kind)
                        .context("Target platform does not support stream metadata updates")?;
                    let (client_id, client_secret) = target
                        .platform
                        .oauth_credentials()
                        .context("Target is missing OAuth client credentials")?;
                    let provider = client.oauth_provider();
                    let token = app
                        .oauth
                        .valid_access_token(&target.id, &provider, client_id, client_secret)
                        .await?;
                    let update = StreamInfoUpdate { title, category_id };
                    client
                        .update_stream_info(&app.http_client, &token, client_id, &target, &update)
                        .await
                }
                .await;

                match result {
                    Ok(detail) => PlatformUpdateResult {
                        target_id: target.id,
                        target_name: target.name,
                        platform: kind,
                        ok: true,
                        detail,
                    },
                    Err(error) => PlatformUpdateResult {
                        target_id: target.id,
                        target_name: target.name,
                        platform: kind,
                        ok: false,
                        detail: format!("{error:#}"),
                    },
                }
            }));
        }

        let mut results = Vec::with_capacity(tasks.len());
        for task in tasks {
            if let Ok(res) = task.await {
                results.push(res);
            }
        }
        results
    }
}
