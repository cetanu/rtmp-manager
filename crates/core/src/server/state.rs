use crate::chat::ChatHandle;
use crate::config::ConfigHandle;
use crate::metrics::Metrics;
use crate::notifications::NotificationLog;
use crate::server::stream_actor::StreamHandle;
use crate::telemetry::Telemetry;
use crate::webhook_audit::WebhookAudit;
use anyhow::Result;
use reqwest::Client;
use std::sync::Arc;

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
    pub notification_log: NotificationLog,
    pub webhook_audit: Arc<WebhookAudit>,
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
        let notification_log = NotificationLog::new(config_handle.database().clone());
        let stream = StreamHandle::spawn(
            listen_port,
            Arc::clone(&metrics),
            Arc::clone(&telemetry),
            http_client.clone(),
            &config_handle,
            notification_log.clone(),
        )
        .await?;
        let chat = ChatHandle::spawn_with_database(
            config_handle.database().clone(),
            initial_config.chat.queue_capacity,
            initial_config.chat.poll_results_seconds,
            http_client.clone(),
            Arc::clone(&metrics),
            stream.subscribe_status(),
        )
        .await?
        .with_telemetry(Arc::clone(&telemetry));
        telemetry.spawn_reporter(config_handle.clone(), Arc::clone(&metrics));
        let handle = Self {
            stream,
            chat,
            config: config_handle,
            metrics,
            telemetry,
            http_client,
            notification_log,
            webhook_audit: Arc::new(WebhookAudit::new()),
        };

        handle.apply_chat_config().await?;
        let kick_settings = handle.config.get().chat.clone();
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
        let chat_settings = self.config.get().chat.clone();
        self.chat.apply_config(chat_settings).await
    }

    pub async fn set_queue_mode(&self, enabled: bool) -> Result<()> {
        let (config, changed, _) = self.config.set_queue_mode(enabled).await?;
        if changed {
            self.chat.apply_config(config.chat.clone()).await?;
        }
        Ok(())
    }

    pub async fn set_youtube_polling(&self, enabled: bool) -> Result<()> {
        let (config, changed, _) = self.config.set_youtube_polling(enabled).await?;
        if changed {
            self.chat.set_youtube_polling(config.chat.clone()).await?;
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
        if current.chat.kick_webhook_enabled == enabled {
            return Ok(());
        }
        crate::chat::kick::set_chat_subscription(&self.http_client, &current.chat, enabled).await?;
        if enabled {
            crate::chat::kick::refresh_public_key(&self.http_client).await?;
        }
        let (_, changed, _) = self.config.set_kick_webhook(enabled).await?;
        if changed {
            tracing::info!(enabled, "Kick webhook ingestion changed");
        }
        Ok(())
    }
}
