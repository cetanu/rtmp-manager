//! Platform integration trait and per-platform API clients for OAuth, categories, and stream info.

pub mod kick;
pub mod twitch;
pub mod x;
pub mod youtube;

use crate::config::{TargetConfig, TargetPlatformKind};
use crate::oauth::{OAuthAccount, OAuthProviderConfig, ValidToken};
use anyhow::Result;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StreamCategory {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StreamInfoUpdate {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub category_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlatformUpdateResult {
    pub target_id: String,
    pub target_name: String,
    pub platform: TargetPlatformKind,
    pub ok: bool,
    pub detail: String,
}

/// Polymorphic interface for platform-specific OAuth, category search, and stream metadata updates.
pub trait StreamPlatform: Send + Sync {
    fn kind(&self) -> TargetPlatformKind;

    fn oauth_provider(&self) -> OAuthProviderConfig;

    fn supports_categories(&self) -> bool {
        true
    }

    fn fetch_account_identity<'a>(
        &'a self,
        http: &'a Client,
        access_token: &'a str,
        client_id: &'a str,
    ) -> BoxFuture<'a, Result<OAuthAccount>>;

    fn search_categories<'a>(
        &'a self,
        http: &'a Client,
        access_token: &'a str,
        client_id: &'a str,
        query: &'a str,
    ) -> BoxFuture<'a, Result<Vec<StreamCategory>>>;

    fn update_stream_info<'a>(
        &'a self,
        http: &'a Client,
        token: &'a ValidToken,
        client_id: &'a str,
        target: &'a TargetConfig,
        update: &'a StreamInfoUpdate,
    ) -> BoxFuture<'a, Result<String>>;
}

/// Returns the platform client implementation for a target platform kind, or `None` for `Generic`.
pub fn platform_client(kind: TargetPlatformKind) -> Option<Box<dyn StreamPlatform>> {
    match kind {
        TargetPlatformKind::Generic => None,
        TargetPlatformKind::Twitch => Some(Box::new(twitch::TwitchPlatform)),
        TargetPlatformKind::YouTube => Some(Box::new(youtube::YouTubePlatform)),
        TargetPlatformKind::Kick => Some(Box::new(kick::KickPlatform)),
        TargetPlatformKind::X => Some(Box::new(x::XPlatform)),
    }
}
