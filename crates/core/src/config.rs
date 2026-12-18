use crate::chat::automations::{self, AutomationDefinition, alerts::ExportedMedia};
use crate::util::non_empty;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_valid::Validate;
use std::collections::BTreeMap;
use std::fs;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{Mutex, watch};

pub const MAX_TARGET_COUNT: usize = 10;
pub const MAX_TARGET_GROUP_COUNT: usize = 10;
pub const MAX_TEST_STREAM_DURATION_SECS: u64 = 300;
pub const MAX_EVENT_VARIABLES: usize = 64;
pub const MAX_EVENT_VARIABLE_VALUE_BYTES: usize = 8192;

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq, Validate)]
pub struct EventVariable {
    #[validate(min_length = 1, message = "Variable value must not be empty")]
    #[validate(max_length = 8192)]
    pub value: String,
    #[serde(default)]
    pub secret: bool,
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq, Validate)]
pub struct ServerSettings {
    #[serde(default = "default_listen")]
    pub listen: SocketAddr,

    #[serde(default = "default_srt_listen")]
    pub srt_listen: SocketAddr,

    #[serde(default = "default_srt_enabled")]
    pub srt_enabled: bool,

    #[serde(default = "default_api_listen")]
    pub api_listen: SocketAddr,

    #[serde(default)]
    pub public_base_url: Option<String>,

    #[serde(default = "default_test_stream_duration_secs")]
    #[validate(minimum = 1)]
    #[validate(maximum = MAX_TEST_STREAM_DURATION_SECS)]
    pub test_stream_duration_secs: u64,

    #[serde(default)]
    #[validate(max_length = 256)]
    #[validate(
        pattern = r"^[A-Za-z0-9_-]*$",
        message = "Ingest stream key must contain only ASCII letters, numbers, hyphens, or underscores"
    )]
    pub ingest_stream_key: String,

    #[serde(default = "default_true")]
    pub telemetry_enabled: bool,

    #[serde(default = "default_true")]
    pub telemetry_environment: bool,

    #[serde(default = "default_true")]
    pub telemetry_usage: bool,

    #[serde(default = "default_true")]
    pub telemetry_errors: bool,
}

fn default_listen() -> SocketAddr {
    SocketAddr::from(([0, 0, 0, 0], 1935))
}

fn default_srt_listen() -> SocketAddr {
    SocketAddr::from(([0, 0, 0, 0], 6000))
}

fn default_srt_enabled() -> bool {
    false
}

fn default_api_listen() -> SocketAddr {
    SocketAddr::from(([0, 0, 0, 0], 3000))
}

fn default_test_stream_duration_secs() -> u64 {
    15
}

impl Default for ServerSettings {
    fn default() -> Self {
        Self {
            listen: default_listen(),
            srt_listen: default_srt_listen(),
            srt_enabled: default_srt_enabled(),
            api_listen: default_api_listen(),
            public_base_url: None,
            test_stream_duration_secs: default_test_stream_duration_secs(),
            ingest_stream_key: String::new(),
            telemetry_enabled: true,
            telemetry_environment: true,
            telemetry_usage: true,
            telemetry_errors: true,
        }
    }
}

impl ServerSettings {
    /// Returns the base URL used to construct OAuth redirect URIs.
    pub fn effective_public_base_url(&self) -> String {
        if let Some(url) = self
            .public_base_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
        {
            url.trim_end_matches('/').to_string()
        } else {
            format!("http://localhost:{}", self.api_listen.port())
        }
    }

    /// Returns the exact OAuth callback URL to register with platform developer portals.
    pub fn oauth_redirect_uri(&self) -> String {
        format!("{}/api/oauth/callback", self.effective_public_base_url())
    }
}

pub fn generate_target_id() -> String {
    let mut bytes = [0_u8; 16];
    let _ = aws_lc_rs::rand::fill(&mut bytes);
    uuid::Builder::from_random_bytes(bytes)
        .into_uuid()
        .to_string()
}

#[derive(Debug, Deserialize, Serialize, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum TargetPlatformKind {
    #[default]
    Generic,
    Twitch,
    #[serde(rename = "youtube", alias = "you_tube")]
    YouTube,
    Kick,
    X,
}

impl TargetPlatformKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Generic => "generic",
            Self::Twitch => "twitch",
            Self::YouTube => "youtube",
            Self::Kick => "kick",
            Self::X => "x",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Generic => "Generic RTMP",
            Self::Twitch => "Twitch",
            Self::YouTube => "YouTube",
            Self::Kick => "Kick",
            Self::X => "X Live",
        }
    }

    pub fn default_target_name(self) -> &'static str {
        match self {
            Self::Generic => "New Target",
            Self::Twitch => "Twitch",
            Self::YouTube => "YouTube Live",
            Self::Kick => "Kick",
            Self::X => "X Live",
        }
    }

    pub fn default_rtmp_url(self) -> &'static str {
        match self {
            Self::Generic => "",
            Self::Twitch => "rtmp://live.twitch.tv/app/",
            Self::YouTube => "rtmp://a.rtmp.youtube.com/live2/",
            Self::Kick => "",
            Self::X => "",
        }
    }

    pub fn rtmp_url_placeholder(self) -> &'static str {
        match self {
            Self::Generic => "rtmp://example.com/live",
            Self::Twitch => "rtmp://live.twitch.tv/app/",
            Self::YouTube => "rtmp://a.rtmp.youtube.com/live2/",
            Self::Kick => "rtmps://<ingest>.global-contribute.live-video.net/app/",
            Self::X => "rtmp://<region>.pscp.tv:80/x",
        }
    }

    pub fn public_url_placeholder(self) -> &'static str {
        match self {
            Self::Generic => "https://example.com/live",
            Self::Twitch => "https://twitch.tv/<channel>",
            Self::YouTube => "https://youtube.com/@<username>",
            Self::Kick => "https://kick.com/<channel>",
            Self::X => "https://x.com/<username>/live",
        }
    }

    pub fn default_platform(self) -> TargetPlatform {
        match self {
            Self::Generic => TargetPlatform::Generic,
            Self::Twitch => TargetPlatform::Twitch {
                channel: None,
                client_id: None,
                client_secret: None,
            },
            Self::YouTube => TargetPlatform::YouTube {
                client_id: None,
                client_secret: None,
                api_key: None,
                live_chat_id: None,
                video_id: None,
                channel_id: None,
                min_poll_interval_secs: default_youtube_min_poll_interval_secs(),
                adaptive_polling: true,
                polling_enabled: false,
            },
            Self::Kick => TargetPlatform::Kick {
                client_id: None,
                client_secret: None,
                channel: None,
                webhook_enabled: false,
            },
            Self::X => TargetPlatform::X {
                api_key: None,
                api_secret: None,
                client_id: None,
                client_secret: None,
                webhook_enabled: false,
            },
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "generic" => Some(Self::Generic),
            "twitch" => Some(Self::Twitch),
            "youtube" => Some(Self::YouTube),
            "kick" => Some(Self::Kick),
            "x" => Some(Self::X),
            _ => None,
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, Default, PartialEq, Eq, Validate)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TargetPlatform {
    #[default]
    Generic,
    Twitch {
        #[serde(default)]
        channel: Option<String>,
        #[serde(default)]
        client_id: Option<String>,
        #[serde(default)]
        client_secret: Option<String>,
    },
    #[serde(rename = "youtube", alias = "you_tube")]
    YouTube {
        #[serde(default)]
        client_id: Option<String>,
        #[serde(default)]
        client_secret: Option<String>,
        #[serde(default)]
        api_key: Option<String>,
        #[serde(default)]
        live_chat_id: Option<String>,
        #[serde(default)]
        video_id: Option<String>,
        #[serde(default)]
        channel_id: Option<String>,
        #[serde(default = "default_youtube_min_poll_interval_secs")]
        #[validate(minimum = 1)]
        min_poll_interval_secs: u64,
        #[serde(default = "default_true")]
        adaptive_polling: bool,
        #[serde(default)]
        polling_enabled: bool,
    },
    Kick {
        #[serde(default)]
        client_id: Option<String>,
        #[serde(default)]
        client_secret: Option<String>,
        #[serde(default)]
        channel: Option<String>,
        #[serde(default)]
        webhook_enabled: bool,
    },
    X {
        #[serde(default)]
        api_key: Option<String>,
        #[serde(default)]
        api_secret: Option<String>,
        #[serde(default)]
        client_id: Option<String>,
        #[serde(default)]
        client_secret: Option<String>,
        #[serde(default)]
        webhook_enabled: bool,
    },
}

impl TargetPlatform {
    pub fn kind(&self) -> TargetPlatformKind {
        match self {
            Self::Generic => TargetPlatformKind::Generic,
            Self::Twitch { .. } => TargetPlatformKind::Twitch,
            Self::YouTube { .. } => TargetPlatformKind::YouTube,
            Self::Kick { .. } => TargetPlatformKind::Kick,
            Self::X { .. } => TargetPlatformKind::X,
        }
    }

    /// Derives a default public watch URL from platform-specific fields when available.
    pub fn default_public_url(&self) -> Option<String> {
        match self {
            Self::Generic | Self::X { .. } => None,
            Self::Twitch {
                channel: Some(ch), ..
            } => {
                let ch = ch.trim().trim_start_matches('#');
                (!ch.is_empty()).then(|| format!("https://twitch.tv/{ch}"))
            }
            Self::Kick {
                channel: Some(ch), ..
            } => {
                let ch = ch.trim();
                (!ch.is_empty()).then(|| format!("https://kick.com/{ch}"))
            }
            Self::YouTube {
                video_id,
                channel_id,
                ..
            } => {
                if let Some(vid) = video_id.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
                    return Some(format!("https://youtube.com/watch?v={vid}"));
                }
                let ch = channel_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())?;
                if ch.starts_with("http://") || ch.starts_with("https://") {
                    Some(ch.to_string())
                } else if ch.starts_with('@') {
                    Some(format!("https://youtube.com/{ch}"))
                } else if ch.len() == 24 && ch.starts_with("UC") {
                    Some(format!("https://youtube.com/channel/{ch}"))
                } else {
                    Some(format!("https://youtube.com/@{ch}"))
                }
            }
            _ => None,
        }
    }

    pub fn redact(&mut self) {
        match self {
            Self::Generic => {}
            Self::Twitch { client_secret, .. } => {
                *client_secret = None;
            }
            Self::YouTube {
                client_secret,
                api_key,
                ..
            } => {
                *client_secret = None;
                *api_key = None;
            }
            Self::Kick { client_secret, .. } => {
                *client_secret = None;
            }
            Self::X {
                api_key,
                api_secret,
                client_id,
                client_secret,
                ..
            } => {
                *api_key = None;
                *api_secret = None;
                *client_id = None;
                *client_secret = None;
            }
        }
    }

    pub fn restore_redacted_secrets_from(&mut self, current: &Self) {
        match (self, current) {
            (
                Self::Twitch {
                    client_secret: imported_secret,
                    ..
                },
                Self::Twitch {
                    client_secret: current_secret,
                    ..
                },
            ) => {
                if imported_secret.is_none() {
                    *imported_secret = current_secret.clone();
                }
            }
            (
                Self::YouTube {
                    client_secret: imported_secret,
                    api_key: imported_api_key,
                    ..
                },
                Self::YouTube {
                    client_secret: current_secret,
                    api_key: current_api_key,
                    ..
                },
            ) => {
                if imported_secret.is_none() {
                    *imported_secret = current_secret.clone();
                }
                if imported_api_key.is_none() {
                    *imported_api_key = current_api_key.clone();
                }
            }
            (
                Self::Kick {
                    client_secret: imported_secret,
                    ..
                },
                Self::Kick {
                    client_secret: current_secret,
                    ..
                },
            ) => {
                if imported_secret.is_none() {
                    *imported_secret = current_secret.clone();
                }
            }
            (
                Self::X {
                    api_key: i_api_key,
                    api_secret: i_api_secret,
                    client_id: i_client_id,
                    client_secret: i_client_secret,
                    ..
                },
                Self::X {
                    api_key: c_api_key,
                    api_secret: c_api_secret,
                    client_id: c_client_id,
                    client_secret: c_client_secret,
                    ..
                },
            ) => {
                if i_api_key.is_none() {
                    *i_api_key = c_api_key.clone();
                }
                if i_api_secret.is_none() {
                    *i_api_secret = c_api_secret.clone();
                }
                if i_client_id.is_none() {
                    *i_client_id = c_client_id.clone();
                }
                if i_client_secret.is_none() {
                    *i_client_secret = c_client_secret.clone();
                }
            }
            _ => {}
        }
    }

    pub fn oauth_credentials(&self) -> Option<(&str, &str)> {
        let (id, secret) = match self {
            Self::Generic => return None,
            Self::Twitch {
                client_id,
                client_secret,
                ..
            }
            | Self::YouTube {
                client_id,
                client_secret,
                ..
            }
            | Self::Kick {
                client_id,
                client_secret,
                ..
            }
            | Self::X {
                client_id,
                client_secret,
                ..
            } => (client_id.as_deref()?, client_secret.as_deref()?),
        };
        let id = id.trim();
        let secret = secret.trim();
        (!id.is_empty() && !secret.is_empty()).then_some((id, secret))
    }
}

fn validate_enabled_target_url(
    target: &TargetConfig,
) -> std::result::Result<(), serde_valid::validation::Error> {
    if !target.enabled {
        return Ok(());
    }
    let url = target.url.trim();
    if !url.starts_with("rtmp://") && !url.starts_with("rtmps://") {
        return Err(serde_valid::validation::Error::Custom(format!(
            "Target '{}' must use rtmp:// or rtmps:// scheme",
            target.name
        )));
    }
    Ok(())
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq, Validate)]
pub struct TargetGroupConfig {
    #[serde(default = "generate_target_id")]
    pub id: String,
    #[validate(min_length = 1, message = "Group name must not be empty")]
    #[validate(max_length = 64)]
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq, Validate)]
#[validate(custom = validate_enabled_target_url)]
pub struct TargetConfig {
    #[serde(default = "generate_target_id")]
    pub id: String,
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub stream_key: String,
    #[serde(default)]
    pub public_url: Option<String>,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub group_id: Option<String>,
    #[serde(default)]
    #[validate]
    pub platform: TargetPlatform,
}

fn validate_web_auth_pair(
    auth: &WebAuthSettings,
) -> std::result::Result<(), serde_valid::validation::Error> {
    let username_set = !auth.username.trim().is_empty();
    let password_set = !auth.password.is_empty();
    if username_set != password_set {
        return Err(serde_valid::validation::Error::Custom(
            "Web authentication username and password must either both be set or both be empty"
                .to_string(),
        ));
    }
    if password_set && auth.password.len() < 12 {
        return Err(serde_valid::validation::Error::Custom(
            "Web authentication password must be at least 12 characters".to_string(),
        ));
    }
    Ok(())
}

#[derive(Debug, Deserialize, Serialize, Clone, Default, PartialEq, Eq, Validate)]
#[validate(custom = validate_web_auth_pair)]
pub struct WebAuthSettings {
    #[serde(default)]
    pub backup_passphrase_hash: String,
    #[serde(default)]
    #[validate(
        pattern = r"^[^:]*$",
        message = "Web authentication username must not contain ':'"
    )]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    #[validate(
        pattern = r"^$|^[A-Za-z0-9_-]{16,}$",
        message = "Overlay access token must be empty or at least 16 ASCII letters, numbers, hyphens, or underscores"
    )]
    pub overlay_token: String,
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq, Validate)]
pub struct ChatSettings {
    #[serde(default = "default_spam_window_secs")]
    #[validate(minimum = 1)]
    pub spam_window_secs: u64,
    #[serde(default = "default_true")]
    pub queue_mode: bool,
    #[serde(default = "default_chat_queue_capacity")]
    #[validate(minimum = 1)]
    pub queue_capacity: usize,
    #[serde(default)]
    pub twitch_channel: Option<String>,
    #[serde(default)]
    pub youtube_api_key: Option<String>,
    #[serde(default)]
    pub youtube_live_chat_id: Option<String>,
    #[serde(default)]
    pub youtube_video_id: Option<String>,
    #[serde(default)]
    pub youtube_channel_id: Option<String>,
    #[serde(default = "default_youtube_min_poll_interval_secs")]
    #[validate(minimum = 1)]
    pub youtube_min_poll_interval_secs: u64,
    #[serde(default = "default_true")]
    pub youtube_adaptive_polling: bool,
    #[serde(default)]
    pub youtube_polling_enabled: bool,
    #[serde(default)]
    pub x_api_key: Option<String>,
    #[serde(default)]
    pub x_api_secret: Option<String>,
    #[serde(default)]
    pub x_client_id: Option<String>,
    #[serde(default)]
    pub x_client_secret: Option<String>,
    #[serde(default)]
    pub x_webhook_enabled: bool,
    #[serde(default)]
    pub kick_client_id: Option<String>,
    #[serde(default)]
    pub kick_client_secret: Option<String>,
    #[serde(default)]
    pub kick_channel: Option<String>,
    #[serde(default)]
    pub kick_webhook_enabled: bool,
    #[serde(default = "default_pomodoro_minutes")]
    #[validate(minimum = 1)]
    #[validate(maximum = 45)]
    pub pomodoro_minutes: u64,
    #[serde(default = "default_pomodoro_message")]
    #[validate(max_length = 280)]
    pub pomodoro_message: String,
    #[serde(default = "default_poll_results_seconds")]
    #[validate(minimum = 1)]
    #[validate(maximum = 300)]
    pub poll_results_seconds: u64,
}

fn default_chat_queue_capacity() -> usize {
    500
}

fn default_spam_window_secs() -> u64 {
    30
}

fn default_youtube_min_poll_interval_secs() -> u64 {
    5
}

fn default_true() -> bool {
    true
}

fn default_pomodoro_minutes() -> u64 {
    25
}

fn default_pomodoro_message() -> String {
    crate::chat::POMODORO_DEFAULT_MESSAGE.to_string()
}

pub fn default_poll_results_seconds() -> u64 {
    15
}

impl Default for ChatSettings {
    fn default() -> Self {
        Self {
            spam_window_secs: default_spam_window_secs(),
            queue_mode: true,
            queue_capacity: default_chat_queue_capacity(),
            twitch_channel: None,
            youtube_api_key: None,
            youtube_live_chat_id: None,
            youtube_video_id: None,
            youtube_channel_id: None,
            youtube_min_poll_interval_secs: default_youtube_min_poll_interval_secs(),
            youtube_adaptive_polling: true,
            youtube_polling_enabled: false,
            x_api_key: None,
            x_api_secret: None,
            x_client_id: None,
            x_client_secret: None,
            x_webhook_enabled: false,
            kick_client_id: None,
            kick_client_secret: None,
            kick_channel: None,
            kick_webhook_enabled: false,
            pomodoro_minutes: default_pomodoro_minutes(),
            pomodoro_message: default_pomodoro_message(),
            poll_results_seconds: default_poll_results_seconds(),
        }
    }
}

fn validate_event_variables_map(
    variables: &BTreeMap<String, EventVariable>,
) -> std::result::Result<(), serde_valid::validation::Error> {
    for (name, var) in variables {
        validate_event_variable_name(name)
            .map_err(|error| serde_valid::validation::Error::Custom(error.to_string()))?;
        var.validate()
            .map_err(|error| serde_valid::validation::Error::Custom(error.to_string()))?;
    }
    Ok(())
}

#[derive(Debug, Deserialize, Serialize, Clone, Default, PartialEq, Eq, Validate)]
pub struct AppConfig {
    #[serde(default)]
    #[validate]
    pub server: ServerSettings,

    #[serde(default)]
    #[validate(max_properties = 64)]
    #[validate(custom = validate_event_variables_map)]
    pub event_variables: BTreeMap<String, EventVariable>,

    #[serde(default)]
    #[validate(max_items = 10)]
    #[validate]
    pub targets: Vec<TargetConfig>,

    #[serde(default)]
    #[validate(max_items = 10)]
    #[validate]
    pub target_groups: Vec<TargetGroupConfig>,

    #[serde(default)]
    #[validate]
    pub web_auth: WebAuthSettings,

    #[serde(default)]
    #[validate]
    pub chat: ChatSettings,
}

#[derive(Debug, Deserialize, Serialize, Clone, Default, PartialEq, Eq)]
pub struct ConfigExport {
    #[serde(flatten)]
    pub config: AppConfig,

    #[serde(default)]
    pub automations: Vec<AutomationDefinition>,

    #[serde(default)]
    pub media: Vec<ExportedMedia>,
}

#[derive(Debug, Clone)]
pub struct ImportOutcome {
    pub config: Arc<AppConfig>,
    pub changed: bool,
    pub chat_changed: bool,
    pub automations_changed: bool,
    pub media_changed: bool,
}

#[derive(Debug, Deserialize)]
struct RawImportedConfig {
    #[serde(flatten)]
    config: AppConfig,

    #[serde(default)]
    automations: Option<Vec<AutomationDefinition>>,

    #[serde(default)]
    media: Option<Vec<ExportedMedia>>,
}

impl AppConfig {
    /// Returns the configuration shape safe for API and JSON export.
    pub fn redacted(&self) -> Self {
        let mut redacted = self.clone();
        redacted.server.ingest_stream_key.clear();
        for var in redacted.event_variables.values_mut() {
            if var.secret {
                var.value.clear();
            }
        }
        for target in &mut redacted.targets {
            target.stream_key.clear();
            target.platform.redact();
        }
        redacted.web_auth.password.clear();
        redacted.web_auth.backup_passphrase_hash.clear();
        redacted.web_auth.overlay_token.clear();
        redacted.chat.youtube_api_key = None;
        redacted.chat.x_api_key = None;
        redacted.chat.x_api_secret = None;
        redacted.chat.x_client_id = None;
        redacted.chat.x_client_secret = None;
        redacted.chat.kick_client_id = None;
        redacted.chat.kick_client_secret = None;
        redacted
    }

    /// Finds a target by its stable ID.
    pub fn find_target(&self, id: &str) -> Option<&TargetConfig> {
        self.targets.iter().find(|target| target.id == id)
    }

    /// Resolves effective chat settings by overlaying typed target platform
    /// configurations onto legacy `chat` fields.
    pub fn effective_chat_settings(&self) -> ChatSettings {
        let mut chat = self.chat.clone();

        for target in &self.targets {
            match &target.platform {
                TargetPlatform::Generic => {}
                TargetPlatform::Twitch { channel, .. } => {
                    if channel.as_deref().is_some_and(|c| !c.trim().is_empty()) {
                        chat.twitch_channel = channel.clone();
                    }
                }
                TargetPlatform::YouTube {
                    api_key,
                    live_chat_id,
                    video_id,
                    channel_id,
                    min_poll_interval_secs,
                    adaptive_polling,
                    polling_enabled,
                    ..
                } => {
                    chat.youtube_api_key = api_key.clone().or(chat.youtube_api_key);
                    chat.youtube_live_chat_id = live_chat_id.clone();
                    chat.youtube_video_id = video_id.clone();
                    chat.youtube_channel_id = channel_id.clone();
                    chat.youtube_min_poll_interval_secs = *min_poll_interval_secs;
                    chat.youtube_adaptive_polling = *adaptive_polling;
                    chat.youtube_polling_enabled = *polling_enabled;
                }
                TargetPlatform::Kick {
                    client_id,
                    client_secret,
                    channel,
                    webhook_enabled,
                } => {
                    chat.kick_client_id = client_id.clone();
                    chat.kick_client_secret = client_secret.clone();
                    chat.kick_channel = channel.clone();
                    chat.kick_webhook_enabled = *webhook_enabled;
                }
                TargetPlatform::X {
                    api_key,
                    api_secret,
                    client_id,
                    client_secret,
                    webhook_enabled,
                } => {
                    chat.x_api_key = api_key.clone();
                    chat.x_api_secret = api_secret.clone();
                    chat.x_client_id = client_id.clone();
                    chat.x_client_secret = client_secret.clone();
                    chat.x_webhook_enabled = *webhook_enabled;
                }
            }
        }

        chat
    }

    pub fn split_event_variables(&self) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
        let mut vars = BTreeMap::new();
        let mut secrets = BTreeMap::new();
        for (name, variable) in &self.event_variables {
            if variable.secret {
                secrets.insert(name.clone(), variable.value.clone());
            } else {
                vars.insert(name.clone(), variable.value.clone());
            }
        }
        (vars, secrets)
    }

    /// Validate configuration fields via `serde_valid::Validate`.
    pub fn validate(&self) -> Result<()> {
        serde_valid::Validate::validate(self).map_err(|error| anyhow::anyhow!(error.to_string()))
    }

    /// Merges submitted form fields into the current configuration, preserving omitted or secret fields.
    /// Returns the group a target belongs to, if any.
    pub fn group_for_target(&self, target: &TargetConfig) -> Option<&TargetGroupConfig> {
        let group_id = target.group_id.as_deref()?;
        self.target_groups.iter().find(|group| group.id == group_id)
    }

    /// Returns whether a target is effectively enabled, taking its group's enabled state into account.
    ///
    /// A target is effectively enabled when `target.enabled` is `true` and either it is ungrouped
    /// or its assigned group is also enabled.
    pub fn is_target_effectively_enabled(&self, target: &TargetConfig) -> bool {
        if !target.enabled {
            return false;
        }
        match self.group_for_target(target) {
            Some(group) => group.enabled,
            None => true,
        }
    }

    /// Clears any target `group_id` that does not reference an existing group.
    pub fn normalize_target_group_refs(&mut self) {
        for target in &mut self.targets {
            if let Some(ref gid) = target.group_id
                && !self.target_groups.iter().any(|group| group.id == *gid)
            {
                target.group_id = None;
            }
        }
    }

    /// Returns all targets that are effectively enabled for streaming/testing.
    pub fn effective_enabled_targets(&self) -> Vec<TargetConfig> {
        self.targets
            .iter()
            .filter(|target| self.is_target_effectively_enabled(target))
            .cloned()
            .collect()
    }

    pub fn merge_form(&self, form: ConfigForm) -> Result<Self> {
        let mut config = self.clone();

        if let Some(server) = form.server {
            merge_server(&mut config, server)?;
        }
        if let Some(auth_fields) = form.web_auth {
            merge_web_auth(&mut config, auth_fields)?;
        }
        if let Some(chat) = form.chat {
            merge_chat(&mut config, chat);
        }
        if let Some(group_fields) = form.target_groups {
            merge_target_groups(&mut config, group_fields)?;
        }
        if let Some(target_fields) = form.targets {
            merge_targets(&mut config, target_fields)?;
        }
        apply_action(&mut config, form.action.unwrap_or(FormAction::Save))?;

        Ok(config)
    }

    async fn merge_form_async(&self, form: ConfigForm) -> Result<Self> {
        let mut config = self.clone();

        if let Some(server) = form.server {
            merge_server(&mut config, server)?;
        }
        if let Some(auth_fields) = form.web_auth {
            merge_web_auth_async(&mut config, auth_fields).await?;
        }
        if let Some(chat) = form.chat {
            merge_chat(&mut config, chat);
        }
        if let Some(group_fields) = form.target_groups {
            merge_target_groups(&mut config, group_fields)?;
        }
        if let Some(target_fields) = form.targets {
            merge_targets(&mut config, target_fields)?;
        }
        apply_action(&mut config, form.action.unwrap_or(FormAction::Save))?;

        Ok(config)
    }

    /// Parses imported configuration JSON bytes.
    #[cfg(test)]
    fn parse_imported(body: &[u8]) -> Result<Self> {
        let config = Self::parse_imported_unvalidated(body)?;
        config.validate()?;
        Ok(config)
    }

    #[cfg(test)]
    fn parse_imported_unvalidated(body: &[u8]) -> Result<Self> {
        Ok(parse_imported_bundle(body)?.config)
    }
}

fn parse_imported_bundle(body: &[u8]) -> Result<RawImportedConfig> {
    let value: serde_json::Value =
        serde_json::from_slice(body).context("Invalid JSON configuration")?;
    let object = value
        .as_object()
        .context("The JSON configuration must be an object")?;

    for field in ["server", "targets", "web_auth", "chat"] {
        if !object.contains_key(field) {
            bail!("JSON configuration is missing required field '{field}'");
        }
    }

    let mut parsed: RawImportedConfig =
        serde_json::from_value(value).context("Invalid configuration structure")?;
    parsed.config.normalize_target_group_refs();
    Ok(parsed)
}

fn merge_server(config: &mut AppConfig, form: ServerForm) -> Result<()> {
    config.server = ServerSettings {
        listen: parse_address(form.listen, config.server.listen, "RTMP listen")?,
        srt_listen: parse_address(form.srt_listen, config.server.srt_listen, "SRT listen")?,
        srt_enabled: form.srt_enabled,
        api_listen: parse_address(form.api_listen, config.server.api_listen, "API listen")?,
        public_base_url: match form.public_base_url {
            Some(value) => non_empty(Some(value)).map(|v| v.trim_end_matches('/').to_string()),
            None => config.server.public_base_url.clone(),
        },
        test_stream_duration_secs: form
            .test_stream_duration_secs
            .unwrap_or(config.server.test_stream_duration_secs),
        ingest_stream_key: updated_secret(
            form.ingest_stream_key,
            form.clear_ingest_stream_key,
            Some(config.server.ingest_stream_key.clone()),
        )
        .unwrap_or_default(),
        telemetry_enabled: form.telemetry_enabled,
        telemetry_environment: form.telemetry_environment,
        telemetry_usage: form.telemetry_usage,
        telemetry_errors: form.telemetry_errors,
    };
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum BackupPassphraseUpdate {
    Keep(String),
    Clear,
    VerifyAndClear {
        stored_hash: String,
        current_passphrase: String,
    },
    HashNew {
        new_passphrase: String,
    },
    VerifyAndHashNew {
        stored_hash: String,
        current_passphrase: String,
        new_passphrase: String,
    },
}

impl BackupPassphraseUpdate {
    fn plan(existing_hash: &str, form: &WebAuthForm) -> Self {
        let is_clearing = form.clear_backup_passphrase;
        let new_passphrase = form
            .backup_passphrase
            .as_deref()
            .filter(|p| !p.is_empty())
            .map(str::to_owned);

        if !existing_hash.is_empty() {
            if is_clearing {
                Self::VerifyAndClear {
                    stored_hash: existing_hash.to_owned(),
                    current_passphrase: form.current_backup_passphrase.clone().unwrap_or_default(),
                }
            } else if let Some(new_passphrase) = new_passphrase {
                Self::VerifyAndHashNew {
                    stored_hash: existing_hash.to_owned(),
                    current_passphrase: form.current_backup_passphrase.clone().unwrap_or_default(),
                    new_passphrase,
                }
            } else {
                Self::Keep(existing_hash.to_owned())
            }
        } else if is_clearing {
            Self::Clear
        } else if let Some(new_passphrase) = new_passphrase {
            Self::HashNew { new_passphrase }
        } else {
            Self::Clear
        }
    }

    #[cfg(test)]
    fn requires_blocking_kdf(&self) -> bool {
        !matches!(self, Self::Keep(_) | Self::Clear)
    }

    fn resolve_sync(self) -> Result<String> {
        match self {
            Self::Keep(hash) => Ok(hash),
            Self::Clear => Ok(String::new()),
            Self::VerifyAndClear {
                stored_hash,
                current_passphrase,
            } => {
                if !crate::backup::verify_passphrase(&stored_hash, &current_passphrase) {
                    bail!(
                        "Current backup passphrase is required and must be correct to change or clear it"
                    );
                }
                Ok(String::new())
            }
            Self::HashNew { new_passphrase } => crate::backup::hash_passphrase(&new_passphrase),
            Self::VerifyAndHashNew {
                stored_hash,
                current_passphrase,
                new_passphrase,
            } => {
                if !crate::backup::verify_passphrase(&stored_hash, &current_passphrase) {
                    bail!(
                        "Current backup passphrase is required and must be correct to change or clear it"
                    );
                }
                crate::backup::hash_passphrase(&new_passphrase)
            }
        }
    }

    async fn resolve_async(self) -> Result<String> {
        match self {
            Self::Keep(hash) => Ok(hash),
            Self::Clear => Ok(String::new()),
            work => tokio::task::spawn_blocking(move || work.resolve_sync())
                .await
                .context("Backup passphrase derivation task failed")?,
        }
    }
}

fn apply_web_auth(config: &mut AppConfig, form: WebAuthForm, backup_passphrase_hash: String) {
    config.web_auth = WebAuthSettings {
        backup_passphrase_hash,
        username: form
            .username
            .unwrap_or_else(|| config.web_auth.username.clone())
            .trim()
            .to_string(),
        password: updated_secret(
            form.password,
            form.clear_password,
            Some(config.web_auth.password.clone()),
        )
        .unwrap_or_default(),
        overlay_token: updated_secret(
            form.overlay_token,
            form.clear_overlay_token,
            Some(config.web_auth.overlay_token.clone()),
        )
        .unwrap_or_default(),
    };
}

fn merge_web_auth(config: &mut AppConfig, form: WebAuthForm) -> Result<()> {
    let backup_passphrase_hash =
        BackupPassphraseUpdate::plan(&config.web_auth.backup_passphrase_hash, &form)
            .resolve_sync()?;
    apply_web_auth(config, form, backup_passphrase_hash);
    Ok(())
}

async fn merge_web_auth_async(config: &mut AppConfig, form: WebAuthForm) -> Result<()> {
    let backup_passphrase_hash =
        BackupPassphraseUpdate::plan(&config.web_auth.backup_passphrase_hash, &form)
            .resolve_async()
            .await?;
    apply_web_auth(config, form, backup_passphrase_hash);
    Ok(())
}

fn merge_chat(config: &mut AppConfig, form: ChatForm) {
    config.chat = ChatSettings {
        spam_window_secs: form
            .spam_window_secs
            .unwrap_or(config.chat.spam_window_secs),
        queue_mode: config.chat.queue_mode,
        queue_capacity: form.queue_capacity.unwrap_or(config.chat.queue_capacity),
        twitch_channel: match form.twitch_channel {
            Some(value) => non_empty(Some(value))
                .map(|channel| channel.trim_start_matches('#').to_ascii_lowercase()),
            None => config.chat.twitch_channel.clone(),
        },
        youtube_api_key: updated_secret(
            form.youtube_api_key,
            form.clear_youtube_api_key,
            config.chat.youtube_api_key.clone(),
        ),
        youtube_live_chat_id: match form.youtube_live_chat_id {
            Some(value) => non_empty(Some(value)),
            None => config.chat.youtube_live_chat_id.clone(),
        },
        youtube_video_id: match form.youtube_video_id {
            Some(value) => non_empty(Some(value)),
            None => config.chat.youtube_video_id.clone(),
        },
        youtube_channel_id: match form.youtube_channel_id {
            Some(value) => non_empty(Some(value)),
            None => config.chat.youtube_channel_id.clone(),
        },
        youtube_min_poll_interval_secs: form
            .youtube_min_poll_interval_secs
            .unwrap_or(config.chat.youtube_min_poll_interval_secs),
        youtube_adaptive_polling: form
            .youtube_adaptive_polling
            .unwrap_or(config.chat.youtube_adaptive_polling),
        youtube_polling_enabled: form
            .youtube_polling_enabled
            .unwrap_or(config.chat.youtube_polling_enabled),
        x_api_key: updated_secret(
            form.x_api_key,
            form.clear_x_api_key,
            config.chat.x_api_key.clone(),
        ),
        x_api_secret: updated_secret(
            form.x_api_secret,
            form.clear_x_api_secret,
            config.chat.x_api_secret.clone(),
        ),
        x_client_id: updated_secret(
            form.x_client_id,
            form.clear_x_client_id,
            config.chat.x_client_id.clone(),
        ),
        x_client_secret: updated_secret(
            form.x_client_secret,
            form.clear_x_client_secret,
            config.chat.x_client_secret.clone(),
        ),
        x_webhook_enabled: form
            .x_webhook_enabled
            .unwrap_or(config.chat.x_webhook_enabled),
        kick_client_id: match form.kick_client_id {
            Some(value) => non_empty(Some(value)),
            None => config.chat.kick_client_id.clone(),
        },
        kick_client_secret: updated_secret(
            form.kick_client_secret,
            form.clear_kick_client_secret,
            config.chat.kick_client_secret.clone(),
        ),
        kick_channel: match form.kick_channel {
            Some(value) => {
                non_empty(Some(value)).map(|channel| channel.trim().to_ascii_lowercase())
            }
            None => config.chat.kick_channel.clone(),
        },
        kick_webhook_enabled: form
            .kick_webhook_enabled
            .unwrap_or(config.chat.kick_webhook_enabled),
        pomodoro_minutes: form
            .pomodoro_minutes
            .unwrap_or(config.chat.pomodoro_minutes),
        pomodoro_message: non_empty(form.pomodoro_message)
            .unwrap_or_else(|| config.chat.pomodoro_message.clone()),
        poll_results_seconds: form
            .poll_results_seconds
            .unwrap_or(config.chat.poll_results_seconds),
    };
}

fn merge_target_platform(current: &TargetPlatform, form: TargetFormPlatform) -> TargetPlatform {
    let kind = form.platform_type.unwrap_or_else(|| current.kind());
    match kind {
        TargetPlatformKind::Generic => TargetPlatform::Generic,
        TargetPlatformKind::Twitch => {
            let (cur_channel, cur_client_id, cur_client_secret) = match current {
                TargetPlatform::Twitch {
                    channel,
                    client_id,
                    client_secret,
                } => (channel.clone(), client_id.clone(), client_secret.clone()),
                _ => (None, None, None),
            };
            TargetPlatform::Twitch {
                channel: match form.channel {
                    Some(v) => {
                        non_empty(Some(v)).map(|c| c.trim_start_matches('#').to_ascii_lowercase())
                    }
                    None => cur_channel,
                },
                client_id: match form.client_id {
                    Some(v) => non_empty(Some(v)),
                    None => cur_client_id,
                },
                client_secret: updated_secret(
                    form.client_secret,
                    form.clear_client_secret,
                    cur_client_secret,
                ),
            }
        }
        TargetPlatformKind::YouTube => {
            let (
                cur_client_id,
                cur_client_secret,
                cur_api_key,
                cur_live_chat_id,
                cur_video_id,
                cur_channel_id,
                cur_min_poll,
                cur_polling,
            ) = match current {
                TargetPlatform::YouTube {
                    client_id,
                    client_secret,
                    api_key,
                    live_chat_id,
                    video_id,
                    channel_id,
                    min_poll_interval_secs,
                    polling_enabled,
                    ..
                } => (
                    client_id.clone(),
                    client_secret.clone(),
                    api_key.clone(),
                    live_chat_id.clone(),
                    video_id.clone(),
                    channel_id.clone(),
                    *min_poll_interval_secs,
                    *polling_enabled,
                ),
                _ => (
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    default_youtube_min_poll_interval_secs(),
                    false,
                ),
            };
            TargetPlatform::YouTube {
                client_id: match form.client_id {
                    Some(v) => non_empty(Some(v)),
                    None => cur_client_id,
                },
                client_secret: updated_secret(
                    form.client_secret,
                    form.clear_client_secret,
                    cur_client_secret,
                ),
                api_key: updated_secret(form.api_key, form.clear_api_key, cur_api_key),
                live_chat_id: match form.live_chat_id {
                    Some(v) => non_empty(Some(v)),
                    None => cur_live_chat_id,
                },
                video_id: match form.video_id {
                    Some(v) => non_empty(Some(v)),
                    None => cur_video_id,
                },
                channel_id: match form.channel_id {
                    Some(v) => non_empty(Some(v)),
                    None => cur_channel_id,
                },
                min_poll_interval_secs: form.min_poll_interval_secs.unwrap_or(cur_min_poll),
                adaptive_polling: form.adaptive_polling,
                polling_enabled: form.polling_enabled.unwrap_or(cur_polling),
            }
        }
        TargetPlatformKind::Kick => {
            let (cur_client_id, cur_client_secret, cur_channel, cur_webhook) = match current {
                TargetPlatform::Kick {
                    client_id,
                    client_secret,
                    channel,
                    webhook_enabled,
                } => (
                    client_id.clone(),
                    client_secret.clone(),
                    channel.clone(),
                    *webhook_enabled,
                ),
                _ => (None, None, None, false),
            };
            TargetPlatform::Kick {
                client_id: match form.client_id {
                    Some(v) => non_empty(Some(v)),
                    None => cur_client_id,
                },
                client_secret: updated_secret(
                    form.client_secret,
                    form.clear_client_secret,
                    cur_client_secret,
                ),
                channel: match form.channel {
                    Some(v) => non_empty(Some(v)).map(|c| c.trim().to_ascii_lowercase()),
                    None => cur_channel,
                },
                webhook_enabled: form.webhook_enabled.unwrap_or(cur_webhook),
            }
        }
        TargetPlatformKind::X => {
            let (cur_api_key, cur_api_secret, cur_client_id, cur_client_secret, cur_webhook) =
                match current {
                    TargetPlatform::X {
                        api_key,
                        api_secret,
                        client_id,
                        client_secret,
                        webhook_enabled,
                    } => (
                        api_key.clone(),
                        api_secret.clone(),
                        client_id.clone(),
                        client_secret.clone(),
                        *webhook_enabled,
                    ),
                    _ => (None, None, None, None, false),
                };
            TargetPlatform::X {
                api_key: updated_secret(form.api_key, form.clear_api_key, cur_api_key),
                api_secret: updated_secret(form.api_secret, form.clear_api_secret, cur_api_secret),
                client_id: updated_secret(form.client_id, form.clear_client_id, cur_client_id),
                client_secret: updated_secret(
                    form.client_secret,
                    form.clear_client_secret,
                    cur_client_secret,
                ),
                webhook_enabled: form.webhook_enabled.unwrap_or(cur_webhook),
            }
        }
    }
}

fn merge_target_groups(config: &mut AppConfig, forms: Vec<TargetGroupForm>) -> Result<()> {
    let mut seen_ids = std::collections::HashSet::new();
    let mut merged = Vec::with_capacity(forms.len());
    for group in forms {
        let id = group.id.trim().to_string();
        anyhow::ensure!(!id.is_empty(), "Target group id must not be empty");
        anyhow::ensure!(
            seen_ids.insert(id.clone()),
            "A target group was submitted more than once"
        );
        let name = group.name.trim().to_string();
        anyhow::ensure!(!name.is_empty(), "Group name must not be empty");
        merged.push(TargetGroupConfig {
            id,
            name,
            enabled: group.enabled,
        });
    }
    config.target_groups = merged;
    Ok(())
}

fn merge_targets(config: &mut AppConfig, forms: Vec<TargetForm>) -> Result<()> {
    let mut submitted_indices = std::collections::HashSet::new();
    anyhow::ensure!(
        forms
            .iter()
            .all(|target| submitted_indices.insert(target.original_index)),
        "A target was submitted more than once"
    );
    config.targets = forms
        .into_iter()
        .map(|target| {
            let current = config
                .targets
                .get(target.original_index)
                .with_context(|| format!("Target {} no longer exists", target.original_index))?;
            let platform = merge_target_platform(&current.platform, target.platform);
            let kind = platform.kind();
            let name = {
                let trimmed = target.name.trim();
                if trimmed.is_empty() && kind != TargetPlatformKind::Generic {
                    kind.default_target_name().to_string()
                } else {
                    target.name
                }
            };
            let url = {
                let trimmed = target.url.trim();
                if trimmed.is_empty() {
                    kind.default_rtmp_url().to_string()
                } else {
                    target.url
                }
            };
            let previous_derived = current.platform.default_public_url();
            let next_derived = platform.default_public_url();
            let submitted_public_url = non_empty(target.public_url);
            let public_url = match submitted_public_url {
                None => next_derived,
                Some(ref submitted)
                    if previous_derived.as_deref() == Some(submitted.as_str())
                        && next_derived.is_some() =>
                {
                    next_derived
                }
                some => some,
            };
            let group_id = match target.group_id {
                Some(raw) => non_empty(Some(raw))
                    .filter(|gid| config.target_groups.iter().any(|group| group.id == *gid)),
                None => current
                    .group_id
                    .clone()
                    .filter(|gid| config.target_groups.iter().any(|group| group.id == *gid)),
            };
            Ok(TargetConfig {
                id: if current.id.is_empty() {
                    generate_target_id()
                } else {
                    current.id.clone()
                },
                name,
                url,
                stream_key: non_empty(target.stream_key)
                    .unwrap_or_else(|| current.stream_key.clone()),
                public_url,
                enabled: target.enabled,
                group_id,
                platform,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(())
}

fn apply_action(config: &mut AppConfig, action: FormAction) -> Result<()> {
    match action {
        FormAction::AddTarget(kind) => config.targets.push(TargetConfig {
            id: generate_target_id(),
            name: kind.default_target_name().to_string(),
            url: kind.default_rtmp_url().to_string(),
            stream_key: "".to_string(),
            public_url: None,
            enabled: false,
            group_id: None,
            platform: kind.default_platform(),
        }),
        FormAction::RemoveTarget(index) => {
            anyhow::ensure!(
                index < config.targets.len(),
                "Target {index} does not exist"
            );
            config.targets.remove(index);
        }
        FormAction::Save => {}
    }
    Ok(())
}

pub fn validate_event_variable_name(name: &str) -> Result<()> {
    anyhow::ensure!(
        !name.is_empty() && name.len() <= 64,
        "Variable name must be 1–64 characters"
    );
    let mut bytes = name.bytes();
    let first = bytes.next().unwrap_or_default();
    anyhow::ensure!(
        (first.is_ascii_alphabetic() || first == b'_')
            && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_'),
        "Variable name must start with a letter or '_' and contain only ASCII letters, digits, and '_'"
    );
    Ok(())
}

pub(crate) fn validate_outbound_url(
    value: &str,
    allowed_schemes: &[&str],
    field: &str,
) -> Result<()> {
    let url = reqwest::Url::parse(value.trim())
        .with_context(|| format!("{field} must be a valid URL"))?;
    if !allowed_schemes
        .iter()
        .any(|scheme| url.scheme().eq_ignore_ascii_case(scheme))
    {
        bail!(
            "{field} must use one of these schemes: {}",
            allowed_schemes.join(", ")
        );
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("{field} must not contain credentials");
    }
    let host = url
        .host_str()
        .filter(|host| !host.trim().is_empty())
        .with_context(|| format!("{field} must contain a host"))?;
    let port = url
        .port_or_known_default()
        .or_else(|| match url.scheme() {
            "rtmp" => Some(1935),
            "rtmps" => Some(443),
            _ => None,
        })
        .with_context(|| format!("{field} must specify a port for its scheme"))?;
    let addresses = if let Ok(ip) = host.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, port)]
    } else {
        (host, port)
            .to_socket_addrs()
            .with_context(|| format!("{field} host could not be resolved"))?
            .collect::<Vec<_>>()
    };
    if addresses.is_empty() {
        bail!("{field} host did not resolve to any addresses");
    }
    if let Some(address) = addresses
        .iter()
        .find(|address| is_private_or_local(address.ip()))
    {
        bail!(
            "{field} must not target private, loopback, link-local, multicast, or unspecified address {}",
            address.ip()
        );
    }
    Ok(())
}

fn is_private_or_local(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            address.is_private()
                || address.is_loopback()
                || address.is_link_local()
                || address.is_broadcast()
                || address.is_unspecified()
                || address.is_multicast()
        }
        IpAddr::V6(address) => {
            let segments = address.segments();
            let unique_local = (segments[0] & 0xfe00) == 0xfc00;
            let link_local = (segments[0] & 0xffc0) == 0xfe80;
            unique_local
                || link_local
                || address.is_loopback()
                || address.is_unspecified()
                || address.is_multicast()
                || address
                    .to_ipv4()
                    .is_some_and(|mapped| is_private_or_local(mapped.into()))
        }
    }
}

fn updated_secret(
    submitted: Option<String>,
    clear: bool,
    current: Option<String>,
) -> Option<String> {
    if clear {
        None
    } else {
        non_empty(submitted).or(current)
    }
}

fn parse_address(
    submitted: Option<String>,
    current: SocketAddr,
    field: &str,
) -> Result<SocketAddr> {
    submitted
        .map(|value| {
            value
                .parse()
                .with_context(|| format!("Invalid {field} address"))
        })
        .transpose()
        .map(|value| value.unwrap_or(current))
}

#[derive(Debug, Default, Deserialize)]
pub struct ServerForm {
    pub listen: Option<String>,
    pub srt_listen: Option<String>,
    #[serde(default)]
    pub srt_enabled: bool,
    pub api_listen: Option<String>,
    pub public_base_url: Option<String>,
    pub test_stream_duration_secs: Option<u64>,
    pub ingest_stream_key: Option<String>,
    #[serde(default)]
    pub clear_ingest_stream_key: bool,
    #[serde(default)]
    pub telemetry_enabled: bool,
    #[serde(default)]
    pub telemetry_environment: bool,
    #[serde(default)]
    pub telemetry_usage: bool,
    #[serde(default)]
    pub telemetry_errors: bool,
}

#[derive(Debug, Default, Deserialize)]
pub struct WebAuthForm {
    pub current_backup_passphrase: Option<String>,
    pub backup_passphrase: Option<String>,
    #[serde(default)]
    pub clear_backup_passphrase: bool,
    pub username: Option<String>,
    pub password: Option<String>,
    #[serde(default)]
    pub clear_password: bool,
    pub overlay_token: Option<String>,
    #[serde(default)]
    pub clear_overlay_token: bool,
}

#[derive(Debug, Default, Deserialize)]
pub struct ChatForm {
    pub spam_window_secs: Option<u64>,
    pub queue_capacity: Option<usize>,
    pub twitch_channel: Option<String>,
    pub youtube_api_key: Option<String>,
    #[serde(default)]
    pub clear_youtube_api_key: bool,
    pub youtube_live_chat_id: Option<String>,
    pub youtube_video_id: Option<String>,
    pub youtube_channel_id: Option<String>,
    pub youtube_min_poll_interval_secs: Option<u64>,
    pub youtube_adaptive_polling: Option<bool>,
    pub youtube_polling_enabled: Option<bool>,
    pub x_api_key: Option<String>,
    #[serde(default)]
    pub clear_x_api_key: bool,
    pub x_api_secret: Option<String>,
    #[serde(default)]
    pub clear_x_api_secret: bool,
    pub x_client_id: Option<String>,
    #[serde(default)]
    pub clear_x_client_id: bool,
    pub x_client_secret: Option<String>,
    #[serde(default)]
    pub clear_x_client_secret: bool,
    pub x_webhook_enabled: Option<bool>,
    pub kick_client_id: Option<String>,
    pub kick_client_secret: Option<String>,
    #[serde(default)]
    pub clear_kick_client_secret: bool,
    pub kick_channel: Option<String>,
    pub kick_webhook_enabled: Option<bool>,
    pub pomodoro_minutes: Option<u64>,
    pub pomodoro_message: Option<String>,
    pub poll_results_seconds: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
pub struct TargetFormPlatform {
    #[serde(rename = "type")]
    pub platform_type: Option<TargetPlatformKind>,
    pub channel: Option<String>,
    pub client_id: Option<String>,
    #[serde(default)]
    pub clear_client_id: bool,
    pub client_secret: Option<String>,
    #[serde(default)]
    pub clear_client_secret: bool,
    pub api_key: Option<String>,
    #[serde(default)]
    pub clear_api_key: bool,
    pub api_secret: Option<String>,
    #[serde(default)]
    pub clear_api_secret: bool,
    pub live_chat_id: Option<String>,
    pub video_id: Option<String>,
    pub channel_id: Option<String>,
    pub min_poll_interval_secs: Option<u64>,
    #[serde(default)]
    pub adaptive_polling: bool,
    pub polling_enabled: Option<bool>,
    pub webhook_enabled: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct TargetGroupForm {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub enabled: bool,
}

#[derive(Debug, Deserialize)]
pub struct TargetForm {
    pub original_index: usize,
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub stream_key: Option<String>,
    pub public_url: Option<String>,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub group_id: Option<String>,
    #[serde(default)]
    pub platform: TargetFormPlatform,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormAction {
    Save,
    AddTarget(TargetPlatformKind),
    RemoveTarget(usize),
}

impl<'de> Deserialize<'de> for FormAction {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        match value.as_str() {
            "save" => Ok(Self::Save),
            "add_target" => Ok(Self::AddTarget(TargetPlatformKind::Generic)),
            _ => {
                if let Some(kind) = value.strip_prefix("add_target:") {
                    let kind = TargetPlatformKind::parse(kind)
                        .ok_or_else(|| serde::de::Error::custom("unknown target platform"))?;
                    return Ok(Self::AddTarget(kind));
                }
                let index = value
                    .strip_prefix("remove_target:")
                    .ok_or_else(|| serde::de::Error::custom("unknown form action"))?
                    .parse()
                    .map_err(|_| serde::de::Error::custom("invalid target index"))?;
                Ok(Self::RemoveTarget(index))
            }
        }
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct ConfigForm {
    pub server: Option<ServerForm>,
    pub web_auth: Option<WebAuthForm>,
    pub chat: Option<ChatForm>,
    pub target_groups: Option<Vec<TargetGroupForm>>,
    pub targets: Option<Vec<TargetForm>>,
    pub action: Option<FormAction>,
    pub return_to: Option<String>,
}

impl ConfigForm {
    pub fn is_empty(&self) -> bool {
        self.server.is_none()
            && self.web_auth.is_none()
            && self.chat.is_none()
            && self.target_groups.is_none()
            && self.targets.is_none()
            && !matches!(
                self.action,
                Some(FormAction::AddTarget(_) | FormAction::RemoveTarget(_))
            )
    }
}

#[derive(Debug, toasty::Model)]
#[table = "app_config"]
pub(crate) struct StoredConfig {
    #[key]
    pub(crate) id: i64,
    pub(crate) data: String,
}

/// Toasty-backed SQLite configuration storage.
#[derive(Clone)]
pub struct ConfigStore {
    path: PathBuf,
    database: toasty::Db,
}

impl ConfigStore {
    pub fn database_path<P: AsRef<Path>>(database_path: P) -> Result<PathBuf> {
        let database_path = database_path.as_ref();
        Ok(database_path.to_path_buf())
    }

    pub async fn open<P: AsRef<Path>>(config_path: P) -> Result<(Self, AppConfig)> {
        let config_path = config_path.as_ref();
        let database_path = Self::database_path(config_path)?;
        let database = crate::db::connect(&database_path).await?;
        crate::db::run_migrations(&database)
            .await
            .with_context(|| {
                format!(
                    "Failed to migrate config database '{}'",
                    database_path.display()
                )
            })?;
        Self::open_with_database(config_path, database).await
    }

    pub async fn open_with_database<P: AsRef<Path>>(
        config_path: P,
        database: toasty::Db,
    ) -> Result<(Self, AppConfig)> {
        let config_path = config_path.as_ref();
        let database_path = Self::database_path(config_path)?;
        let running_under_topcoat_dev = std::env::var_os("TOPCOAT_DEV_URL").is_some();
        if !database_path.exists() && !running_under_topcoat_dev {
            bail!(
                "Configuration database '{}' does not exist",
                database_path.display()
            );
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Always enforce 0600, not just on creation: pre-existing files
            // may have been created with a permissive umask.
            if let Err(error) =
                fs::set_permissions(&database_path, fs::Permissions::from_mode(0o600))
            {
                tracing::warn!(%error, path = %database_path.display(), "Failed to secure config database permissions");
            }
        }
        let store = Self {
            path: database_path,
            database,
        };
        let config = match store.load().await? {
            Some(config) => config,
            None => {
                let config = AppConfig::default();
                store.save(&config).await?;
                config
            }
        };

        Ok((store, config))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn database(&self) -> &toasty::Db {
        &self.database
    }

    pub async fn load(&self) -> Result<Option<AppConfig>> {
        let mut database = self.database.clone();
        let record = StoredConfig::filter(StoredConfig::fields().id().eq(1_i64))
            .first()
            .exec(&mut database)
            .await?;
        record
            .map(|record| {
                let mut config: AppConfig = serde_json::from_str(&record.data)
                    .context("Failed to deserialize configuration from Toasty")?;
                config.normalize_target_group_refs();
                Ok(config)
            })
            .transpose()
    }

    pub async fn save(&self, config: &AppConfig) -> Result<()> {
        config.validate()?;
        let data = serde_json::to_string(config)?;
        let mut database = self.database.clone();
        if let Some(mut record) = StoredConfig::filter(StoredConfig::fields().id().eq(1_i64))
            .first()
            .exec(&mut database)
            .await?
        {
            record.update().data(data).exec(&mut database).await?;
        } else {
            toasty::create!(StoredConfig { id: 1, data })
                .exec(&mut database)
                .await?;
        }
        Ok(())
    }
}

/// Lightweight, cloneable handle managing live configuration broadcasts and persistent SQLite storage.
#[derive(Clone)]
pub struct ConfigHandle {
    store: ConfigStore,
    current: watch::Sender<Arc<AppConfig>>,
    update_lock: Arc<Mutex<()>>,
}

impl ConfigHandle {
    pub async fn open<P: AsRef<Path>>(config_path: P) -> Result<(Self, Arc<AppConfig>)> {
        let (store, config) = ConfigStore::open(config_path).await?;
        Self::from_store(store, config)
    }

    pub async fn open_with_database<P: AsRef<Path>>(
        config_path: P,
        database: toasty::Db,
    ) -> Result<(Self, Arc<AppConfig>)> {
        let (store, config) = ConfigStore::open_with_database(config_path, database).await?;
        Self::from_store(store, config)
    }

    fn from_store(store: ConfigStore, config: AppConfig) -> Result<(Self, Arc<AppConfig>)> {
        config.validate()?;
        let config_arc = Arc::new(config);
        let (current, _) = watch::channel(Arc::clone(&config_arc));
        Ok((
            Self {
                store,
                current,
                update_lock: Arc::new(Mutex::new(())),
            },
            config_arc,
        ))
    }

    pub fn database(&self) -> &toasty::Db {
        self.store.database()
    }

    /// Returns the current configuration snapshot with zero lock contention.
    pub fn get(&self) -> Arc<AppConfig> {
        Arc::clone(&self.current.borrow())
    }

    /// Subscribes to live configuration change events.
    pub fn subscribe(&self) -> watch::Receiver<Arc<AppConfig>> {
        self.current.subscribe()
    }

    /// Exports the redacted configuration along with automation rules and uploaded media.
    pub async fn export(&self) -> Result<ConfigExport> {
        self.build_export(true).await
    }

    /// Exports the full configuration (including secrets) along with automation rules and uploaded media.
    pub async fn export_with_secrets(&self) -> Result<ConfigExport> {
        self.build_export(false).await
    }

    async fn build_export(&self, redacted: bool) -> Result<ConfigExport> {
        let config = self.get();
        let config = if redacted {
            config.redacted()
        } else {
            (*config).clone()
        };
        let db = self.database();
        let automations = automations::export_all(db).await?;
        let media = automations::alerts::export_all(db).await?;
        Ok(ConfigExport {
            config,
            automations,
            media,
        })
    }

    pub async fn export_json(&self) -> Result<String> {
        let exported = self.export().await?;
        Ok(serde_json::to_string_pretty(&exported)?)
    }

    /// Merges form updates, validates, persists to SQLite, and broadcasts the updated config.
    /// Returns `(new_config, changed, chat_changed)`.
    pub async fn save_form(&self, form: ConfigForm) -> Result<(Arc<AppConfig>, bool, bool)> {
        let _guard = self.update_lock.lock().await;
        let current_config = self.get();
        let updated = current_config.merge_form_async(form).await?;
        self.save_updated(current_config, updated).await
    }

    pub async fn save_event_variable(
        &self,
        original_name: Option<String>,
        name: String,
        value: String,
        secret: bool,
    ) -> Result<()> {
        let _guard = self.update_lock.lock().await;
        let current = self.get();
        let mut updated = (*current).clone();
        let name = name.trim().to_owned();
        validate_event_variable_name(&name)?;

        let existing = original_name
            .as_deref()
            .and_then(|orig| updated.event_variables.get(orig).cloned());

        if let Some(orig) = original_name.as_deref() {
            if orig != name && updated.event_variables.contains_key(&name) {
                bail!("A variable named '{name}' already exists");
            }
        } else if updated.event_variables.contains_key(&name) {
            bail!("A variable named '{name}' already exists");
        }

        if existing.as_ref().is_some_and(|prev| prev.secret) && !secret {
            bail!("Secret variables cannot be converted back to plain variables");
        }

        let resolved_value = if value.is_empty() {
            match &existing {
                Some(prev) if prev.secret => prev.value.clone(),
                _ => bail!("Variable value cannot be empty"),
            }
        } else {
            value
        };

        if let Some(orig) = original_name.as_deref()
            && orig != name
        {
            updated.event_variables.remove(orig);
        }
        if !updated.event_variables.contains_key(&name) {
            anyhow::ensure!(
                updated.event_variables.len() < MAX_EVENT_VARIABLES,
                "At most {MAX_EVENT_VARIABLES} variables may be configured"
            );
        }
        updated.event_variables.insert(
            name,
            EventVariable {
                value: resolved_value,
                secret,
            },
        );
        self.save_updated(current, updated).await?;
        Ok(())
    }

    pub async fn delete_event_variable(&self, name: &str) -> Result<()> {
        let _guard = self.update_lock.lock().await;
        let current = self.get();
        let mut updated = (*current).clone();
        updated.event_variables.remove(name);
        self.save_updated(current, updated).await?;
        Ok(())
    }

    pub async fn set_queue_mode(&self, enabled: bool) -> Result<(Arc<AppConfig>, bool, bool)> {
        self.set_chat_flag(enabled, |chat, enabled| {
            chat.queue_mode = enabled;
        })
        .await
    }

    pub async fn set_youtube_polling(&self, enabled: bool) -> Result<(Arc<AppConfig>, bool, bool)> {
        let _guard = self.update_lock.lock().await;
        let current_config = self.get();
        let mut updated = (*current_config).clone();
        let mut updated_target = false;
        for target in &mut updated.targets {
            if let TargetPlatform::YouTube {
                polling_enabled, ..
            } = &mut target.platform
            {
                *polling_enabled = enabled;
                updated_target = true;
            }
        }
        if !updated_target {
            updated.chat.youtube_polling_enabled = enabled;
        }
        self.save_updated(current_config, updated).await
    }

    pub async fn set_x_webhook(&self, enabled: bool) -> Result<(Arc<AppConfig>, bool, bool)> {
        let _guard = self.update_lock.lock().await;
        let current_config = self.get();
        let mut updated = (*current_config).clone();
        let mut updated_target = false;
        for target in &mut updated.targets {
            if let TargetPlatform::X {
                webhook_enabled, ..
            } = &mut target.platform
            {
                *webhook_enabled = enabled;
                updated_target = true;
            }
        }
        if !updated_target {
            updated.chat.x_webhook_enabled = enabled;
        }
        self.save_updated(current_config, updated).await
    }

    pub async fn set_kick_webhook(&self, enabled: bool) -> Result<(Arc<AppConfig>, bool, bool)> {
        let _guard = self.update_lock.lock().await;
        let current_config = self.get();
        let mut updated = (*current_config).clone();
        let mut updated_target = false;
        for target in &mut updated.targets {
            if let TargetPlatform::Kick {
                webhook_enabled, ..
            } = &mut target.platform
            {
                *webhook_enabled = enabled;
                updated_target = true;
            }
        }
        if !updated_target {
            updated.chat.kick_webhook_enabled = enabled;
        }
        self.save_updated(current_config, updated).await
    }

    pub async fn set_target_enabled(
        &self,
        index: usize,
        name: Option<&str>,
        enabled: bool,
    ) -> Result<(Arc<AppConfig>, bool, bool)> {
        let _guard = self.update_lock.lock().await;
        let current_config = self.get();
        let mut updated = (*current_config).clone();
        let target = if let Some(name) = name {
            if let Some(target) = updated.targets.iter_mut().find(|t| t.name == name) {
                Some(target)
            } else {
                updated.targets.get_mut(index)
            }
        } else {
            updated.targets.get_mut(index)
        }
        .context("Target not found")?;

        target.enabled = enabled;
        self.save_updated(current_config, updated).await
    }

    /// Toggles chat ingestion (YouTube polling, Kick webhook, or X webhook) on a specific target.
    pub async fn set_target_chat_ingest(
        &self,
        target_id: &str,
        enabled: bool,
    ) -> Result<(Arc<AppConfig>, bool, bool)> {
        let _guard = self.update_lock.lock().await;
        let current_config = self.get();
        let mut updated = (*current_config).clone();
        let target = updated
            .targets
            .iter_mut()
            .find(|t| t.id == target_id)
            .context("Target not found")?;

        match &mut target.platform {
            TargetPlatform::YouTube {
                polling_enabled, ..
            } => {
                *polling_enabled = enabled;
            }
            TargetPlatform::Kick {
                webhook_enabled, ..
            } => {
                *webhook_enabled = enabled;
            }
            TargetPlatform::X {
                webhook_enabled, ..
            } => {
                *webhook_enabled = enabled;
            }
            TargetPlatform::Generic | TargetPlatform::Twitch { .. } => {
                bail!(
                    "Target '{}' does not have a chat ingest toggle",
                    target.name
                );
            }
        }
        self.save_updated(current_config, updated).await
    }

    /// Populates empty channel/public URL fields on a target from a newly connected OAuth account.
    pub async fn apply_oauth_account_defaults(
        &self,
        target_id: &str,
        account_id: &str,
        account_name: &str,
    ) -> Result<bool> {
        let _guard = self.update_lock.lock().await;
        let current_config = self.get();
        let mut updated = (*current_config).clone();
        let Some(target) = updated.targets.iter_mut().find(|t| t.id == target_id) else {
            return Ok(false);
        };

        let mut changed = false;
        match &mut target.platform {
            TargetPlatform::Twitch { channel, .. } => {
                if channel.as_deref().is_none_or(|c| c.trim().is_empty()) {
                    let candidate = account_name.trim().to_ascii_lowercase();
                    if !candidate.is_empty()
                        && candidate.len() <= 25
                        && candidate
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '_')
                    {
                        *channel = Some(candidate);
                        changed = true;
                    }
                }
            }
            TargetPlatform::YouTube {
                channel_id,
                video_id,
                live_chat_id,
                ..
            } => {
                if channel_id.as_deref().is_none_or(|c| c.trim().is_empty())
                    && video_id.as_deref().is_none_or(|v| v.trim().is_empty())
                    && live_chat_id.as_deref().is_none_or(|l| l.trim().is_empty())
                    && !account_id.trim().is_empty()
                {
                    *channel_id = Some(account_id.trim().to_string());
                    changed = true;
                }
            }
            TargetPlatform::Kick { channel, .. } => {
                if channel.as_deref().is_none_or(|c| c.trim().is_empty()) {
                    let candidate = account_name.trim().to_ascii_lowercase();
                    if !candidate.is_empty()
                        && candidate.len() <= 25
                        && candidate
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || "_-".contains(c))
                    {
                        *channel = Some(candidate);
                        changed = true;
                    }
                }
            }
            TargetPlatform::X { .. } => {
                if target
                    .public_url
                    .as_deref()
                    .is_none_or(|u| u.trim().is_empty())
                {
                    let handle = account_name.trim().trim_start_matches('@');
                    if !handle.is_empty() {
                        target.public_url = Some(format!("https://x.com/{handle}/live"));
                        changed = true;
                    }
                }
            }
            TargetPlatform::Generic => {}
        }

        if target
            .public_url
            .as_deref()
            .is_none_or(|u| u.trim().is_empty())
            && let Some(derived) = target.platform.default_public_url()
        {
            target.public_url = Some(derived);
            changed = true;
        }

        if changed {
            let (_, _, chat_changed) = self.save_updated(current_config, updated).await?;
            Ok(chat_changed)
        } else {
            Ok(false)
        }
    }

    /// Appends a new target of the requested platform kind and persists the config.
    pub async fn add_target(
        &self,
        kind: TargetPlatformKind,
    ) -> Result<(Arc<AppConfig>, bool, bool)> {
        let _guard = self.update_lock.lock().await;
        let current_config = self.get();
        let mut updated = (*current_config).clone();
        apply_action(&mut updated, FormAction::AddTarget(kind))?;
        self.save_updated(current_config, updated).await
    }

    /// Removes a target by its stable ID and persists the config.
    pub async fn remove_target(&self, target_id: &str) -> Result<(Arc<AppConfig>, bool, bool)> {
        let _guard = self.update_lock.lock().await;
        let current_config = self.get();
        let mut updated = (*current_config).clone();
        let before = updated.targets.len();
        updated.targets.retain(|target| target.id != target_id);
        anyhow::ensure!(updated.targets.len() < before, "Target not found");
        self.save_updated(current_config, updated).await
    }

    /// Creates a new target group and persists the config.
    pub async fn add_target_group(
        &self,
        name: Option<&str>,
    ) -> Result<(Arc<AppConfig>, bool, bool)> {
        let _guard = self.update_lock.lock().await;
        let current_config = self.get();
        let mut updated = (*current_config).clone();
        anyhow::ensure!(
            updated.target_groups.len() < MAX_TARGET_GROUP_COUNT,
            "Maximum of {MAX_TARGET_GROUP_COUNT} target groups reached"
        );
        let group_name = name
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("Group {}", updated.target_groups.len() + 1));
        updated.target_groups.push(TargetGroupConfig {
            id: generate_target_id(),
            name: group_name,
            enabled: true,
        });
        self.save_updated(current_config, updated).await
    }

    /// Renames a target group by its stable ID and persists the config.
    pub async fn rename_target_group(
        &self,
        group_id: &str,
        name: &str,
    ) -> Result<(Arc<AppConfig>, bool, bool)> {
        let _guard = self.update_lock.lock().await;
        let current_config = self.get();
        let mut updated = (*current_config).clone();
        let group = updated
            .target_groups
            .iter_mut()
            .find(|group| group.id == group_id)
            .context("Target group not found")?;
        let trimmed = name.trim();
        anyhow::ensure!(!trimmed.is_empty(), "Group name must not be empty");
        group.name = trimmed.to_string();
        self.save_updated(current_config, updated).await
    }

    /// Enables or disables an entire target group by its stable ID and persists the config.
    pub async fn set_target_group_enabled(
        &self,
        group_id: &str,
        enabled: bool,
    ) -> Result<(Arc<AppConfig>, bool, bool)> {
        let _guard = self.update_lock.lock().await;
        let current_config = self.get();
        let mut updated = (*current_config).clone();
        let group = updated
            .target_groups
            .iter_mut()
            .find(|group| group.id == group_id)
            .context("Target group not found")?;
        group.enabled = enabled;
        self.save_updated(current_config, updated).await
    }

    /// Removes a target group by its stable ID, ungrouping any targets assigned to it.
    pub async fn remove_target_group(
        &self,
        group_id: &str,
    ) -> Result<(Arc<AppConfig>, bool, bool)> {
        let _guard = self.update_lock.lock().await;
        let current_config = self.get();
        let mut updated = (*current_config).clone();
        let before = updated.target_groups.len();
        updated.target_groups.retain(|group| group.id != group_id);
        anyhow::ensure!(
            updated.target_groups.len() < before,
            "Target group not found"
        );
        for target in &mut updated.targets {
            if target.group_id.as_deref() == Some(group_id) {
                target.group_id = None;
            }
        }
        self.save_updated(current_config, updated).await
    }

    /// Assigns a target to a group, or ungroups it when `group_id` is `None` or empty.
    pub async fn set_target_group(
        &self,
        target_id: &str,
        group_id: Option<&str>,
    ) -> Result<(Arc<AppConfig>, bool, bool)> {
        let _guard = self.update_lock.lock().await;
        let current_config = self.get();
        let mut updated = (*current_config).clone();
        let normalized_group_id = group_id
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned);
        if let Some(ref gid) = normalized_group_id {
            anyhow::ensure!(
                updated.target_groups.iter().any(|group| group.id == *gid),
                "Target group not found"
            );
        }
        let target = updated
            .targets
            .iter_mut()
            .find(|target| target.id == target_id)
            .context("Target not found")?;
        target.group_id = normalized_group_id;
        self.save_updated(current_config, updated).await
    }

    async fn set_chat_flag(
        &self,
        enabled: bool,
        update: impl FnOnce(&mut ChatSettings, bool),
    ) -> Result<(Arc<AppConfig>, bool, bool)> {
        let _guard = self.update_lock.lock().await;
        let current_config = self.get();
        let mut updated = (*current_config).clone();
        update(&mut updated.chat, enabled);
        self.save_updated(current_config, updated).await
    }

    async fn save_updated(
        &self,
        current_config: Arc<AppConfig>,
        updated: AppConfig,
    ) -> Result<(Arc<AppConfig>, bool, bool)> {
        updated.validate()?;

        let changed = updated != *current_config;
        let chat_changed =
            updated.effective_chat_settings() != current_config.effective_chat_settings();

        if changed {
            self.store.save(&updated).await?;
            let new_arc = Arc::new(updated);
            self.current.send_replace(Arc::clone(&new_arc));
            Ok((new_arc, true, chat_changed))
        } else {
            Ok((current_config, false, false))
        }
    }

    /// Parses imported JSON configuration (including optional automations and media),
    /// validates everything up front, persists it, and broadcasts the new config.
    pub async fn import(&self, body: &[u8]) -> Result<ImportOutcome> {
        let _guard = self.update_lock.lock().await;
        let current_config = self.get();
        let raw = parse_imported_bundle(body)?;
        let imported_config = restore_redacted_secrets(&current_config, raw.config);
        imported_config.validate()?;

        let validated_automations = match raw.automations {
            Some(definitions) => Some(automations::validate_definitions(definitions).await?),
            None => None,
        };
        let validated_media = match raw.media {
            Some(items) => Some(automations::alerts::validate_import(items).await?),
            None => None,
        };

        let (config, changed, chat_changed) =
            self.save_updated(current_config, imported_config).await?;

        let automations_changed = if let Some(definitions) = validated_automations {
            automations::replace_all_validated(self.database(), definitions).await?;
            true
        } else {
            false
        };

        let media_changed = if let Some(items) = validated_media {
            automations::alerts::replace_all_validated(self.database(), items).await?;
            true
        } else {
            false
        };

        Ok(ImportOutcome {
            config,
            changed,
            chat_changed,
            automations_changed,
            media_changed,
        })
    }

    pub fn path(&self) -> &Path {
        self.store.path()
    }
}

fn restore_redacted_secrets(current: &AppConfig, mut imported: AppConfig) -> AppConfig {
    if imported.server.ingest_stream_key.is_empty() {
        imported.server.ingest_stream_key = current.server.ingest_stream_key.clone();
    }
    imported.event_variables.retain(|name, var| {
        if var.secret && var.value.is_empty() {
            if let Some(existing) = current.event_variables.get(name)
                && existing.secret
            {
                var.value = existing.value.clone();
                true
            } else {
                false
            }
        } else {
            true
        }
    });
    if imported.web_auth.backup_passphrase_hash.is_empty() {
        imported.web_auth.backup_passphrase_hash = current.web_auth.backup_passphrase_hash.clone();
    }
    if imported.web_auth.password.is_empty() {
        imported.web_auth.password = current.web_auth.password.clone();
    }
    if imported.web_auth.overlay_token.is_empty() {
        imported.web_auth.overlay_token = current.web_auth.overlay_token.clone();
    }
    if imported.chat.youtube_api_key.is_none() {
        imported.chat.youtube_api_key = current.chat.youtube_api_key.clone();
    }
    if imported.chat.x_api_key.is_none() {
        imported.chat.x_api_key = current.chat.x_api_key.clone();
    }
    if imported.chat.x_api_secret.is_none() {
        imported.chat.x_api_secret = current.chat.x_api_secret.clone();
    }
    if imported.chat.x_client_id.is_none() {
        imported.chat.x_client_id = current.chat.x_client_id.clone();
    }
    if imported.chat.x_client_secret.is_none() {
        imported.chat.x_client_secret = current.chat.x_client_secret.clone();
    }
    if imported.chat.kick_client_id.is_none() {
        imported.chat.kick_client_id = current.chat.kick_client_id.clone();
    }
    if imported.chat.kick_client_secret.is_none() {
        imported.chat.kick_client_secret = current.chat.kick_client_secret.clone();
    }
    for imported_target in imported.targets.iter_mut() {
        // Match by stable ID first, then by (name, url): reordered/added/removed
        // targets must never receive another target's secrets.
        let matching_current = current
            .targets
            .iter()
            .find(|current| !imported_target.id.is_empty() && current.id == imported_target.id)
            .or_else(|| {
                current.targets.iter().find(|current| {
                    current.name == imported_target.name && current.url == imported_target.url
                })
            });
        if let Some(current_target) = matching_current {
            if imported_target.stream_key.is_empty() {
                imported_target.stream_key = current_target.stream_key.clone();
            }
            imported_target
                .platform
                .restore_redacted_secrets_from(&current_target.platform);
        }
    }
    imported
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn populated_config() -> AppConfig {
        AppConfig {
            server: ServerSettings {
                listen: "0.0.0.0:1935".parse().unwrap(),
                srt_listen: "0.0.0.0:6000".parse().unwrap(),
                srt_enabled: true,
                api_listen: "10.0.0.1:3000".parse().unwrap(),
                public_base_url: None,
                test_stream_duration_secs: 15,
                ingest_stream_key: "existing-ingest-key".into(),
                telemetry_enabled: true,
                telemetry_environment: true,
                telemetry_usage: true,
                telemetry_errors: true,
            },
            event_variables: BTreeMap::from([
                (
                    "discord_webhook".into(),
                    EventVariable {
                        value: "https://192.0.2.1/hook".into(),
                        secret: true,
                    },
                ),
                (
                    "channel_name".into(),
                    EventVariable {
                        value: "streamer".into(),
                        secret: false,
                    },
                ),
            ]),
            targets: vec![TargetConfig {
                id: "target-twitch-1".into(),
                name: "Twitch".into(),
                url: "rtmps://192.0.2.3/app".into(),
                stream_key: "secret".into(),
                public_url: Some("https://192.0.2.4/watch".into()),
                enabled: true,
                group_id: None,
                platform: TargetPlatform::Generic,
            }],
            target_groups: Vec::new(),
            web_auth: WebAuthSettings {
                backup_passphrase_hash: String::new(),
                username: "operator".into(),
                password: "correct horse battery staple".into(),
                overlay_token: "overlay-token-for-tests".into(),
            },
            chat: ChatSettings {
                twitch_channel: Some("streamer".into()),
                youtube_api_key: Some("youtube-api-key".into()),
                youtube_polling_enabled: true,
                x_api_key: Some("x-api-key".into()),
                x_api_secret: Some("x-api-secret".into()),
                x_client_id: Some("x-client-id".into()),
                x_client_secret: Some("x-client-secret".into()),
                kick_client_id: Some("kick-client-id".into()),
                kick_client_secret: Some("kick-client-secret".into()),
                kick_channel: Some("streamer".into()),
                ..ChatSettings::default()
            },
        }
    }

    #[test]
    fn rejects_unsafe_web_and_ingest_credentials() {
        let mut config = AppConfig::default();
        config.web_auth.username = "operator:name".into();
        config.web_auth.password = "correct horse battery staple".into();
        assert!(config.validate().unwrap_err().to_string().contains("':'"));

        config.web_auth.username = "operator".into();
        config.server.ingest_stream_key = "unsafe/key".into();
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("letters, numbers, hyphens, or underscores")
        );
    }

    #[test]
    fn rejects_excessive_test_duration_and_target_count() {
        let mut config = AppConfig::default();
        config.server.test_stream_duration_secs = MAX_TEST_STREAM_DURATION_SECS + 1;
        assert!(config.validate().is_err());

        config.server.test_stream_duration_secs = 15;
        config.targets = (0..=MAX_TARGET_COUNT)
            .map(|index| TargetConfig {
                id: format!("target-{index}"),
                name: format!("target-{index}"),
                url: "rtmp://192.0.2.10/live".into(),
                stream_key: String::new(),
                public_url: None,
                enabled: false,
                group_id: None,
                platform: TargetPlatform::Generic,
            })
            .collect();
        assert!(config.validate().is_err());
    }

    #[test]
    fn redacted_exports_do_not_contain_credentials() {
        let config = populated_config();
        let redacted = config.redacted();
        let json = serde_json::to_string(&redacted).unwrap();

        assert!(!json.contains("existing-ingest-key"));
        assert!(!json.contains("192.0.2.1/hook"));
        assert!(!json.contains("\"stream_key\":\"secret\""));
        assert!(!json.contains("correct horse battery staple"));
        assert!(!json.contains("youtube-api-key"));
        assert!(!json.contains("kick-client-secret"));
    }

    #[tokio::test]
    async fn stores_and_round_trips_config_with_toasty() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!("rtmp-proxy-config-{unique}"));
        fs::create_dir(&directory).unwrap();
        let database_path = directory.join("config.sqlite3");
        let (store, mut config) = ConfigStore::open(&database_path).await.unwrap();
        config.server.test_stream_duration_secs = 30;
        config.server.ingest_stream_key = "new-ingest-key".into();
        config.event_variables = populated_config().event_variables;
        config.event_variables.insert(
            "discord_webhook".into(),
            EventVariable {
                value: "saved-in-sqlite".into(),
                secret: true,
            },
        );
        config.web_auth = WebAuthSettings {
            backup_passphrase_hash: String::new(),
            username: "operator".into(),
            password: "correct horse battery staple".into(),
            overlay_token: "overlay-token-for-tests".into(),
        };
        config.chat.youtube_video_id = Some("video-id".into());
        config.chat.youtube_api_key = Some("api-key".into());
        store.save(&config).await.unwrap();

        let (_, reloaded) = ConfigStore::open(&database_path).await.unwrap();
        assert_eq!(reloaded.server.test_stream_duration_secs, 30);
        assert_eq!(reloaded.server.ingest_stream_key, "new-ingest-key");
        assert_eq!(
            reloaded
                .event_variables
                .get("discord_webhook")
                .map(|v| v.value.as_str()),
            Some("saved-in-sqlite")
        );
        assert_eq!(reloaded.web_auth.username, "operator");
        assert_eq!(reloaded.web_auth.password, "correct horse battery staple");
        assert_eq!(reloaded.web_auth.overlay_token, "overlay-token-for-tests");
        assert_eq!(reloaded.chat.youtube_video_id.as_deref(), Some("video-id"));

        fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn config_handle_broadcasts_live_updates() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!("rtmp-proxy-handle-{unique}"));
        fs::create_dir(&directory).unwrap();
        let database_path = directory.join("config.sqlite3");
        let (handle, _) = ConfigHandle::open(&database_path).await.unwrap();
        let mut rx = handle.subscribe();
        let exported_before = handle.export_json().await.unwrap();

        let form: ConfigForm = serde_qs::Config::new()
            .use_form_encoding(true)
            .deserialize_str("server%5Btest_stream_duration_secs%5D=42&action=save")
            .unwrap();
        handle.save_form(form).await.unwrap();

        rx.changed().await.unwrap();
        assert_eq!(rx.borrow().server.test_stream_duration_secs, 42);
        assert_eq!(handle.get().server.test_stream_duration_secs, 42);
        let exported_after = handle.export_json().await.unwrap();
        assert_ne!(exported_before, exported_after);
        assert!(exported_after.contains("\"test_stream_duration_secs\": 42"));

        fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn set_target_enabled_persists_and_broadcasts() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!("rtmp-proxy-target-{unique}"));
        fs::create_dir(&directory).unwrap();
        let database_path = directory.join("config.sqlite3");
        let (store, _) = ConfigStore::open(&database_path).await.unwrap();
        store.save(&populated_config()).await.unwrap();
        let (handle, _) = ConfigHandle::open(&database_path).await.unwrap();

        assert!(!handle.get().targets.is_empty());
        let initial_enabled = handle.get().targets[0].enabled;
        assert!(initial_enabled);

        let mut rx = handle.subscribe();
        handle
            .set_target_enabled(0, Some("Twitch"), !initial_enabled)
            .await
            .unwrap();

        rx.changed().await.unwrap();
        assert_eq!(rx.borrow().targets[0].enabled, !initial_enabled);
        assert_eq!(handle.get().targets[0].enabled, !initial_enabled);

        let (reopened, _) = ConfigHandle::open(&database_path).await.unwrap();
        assert_eq!(reopened.get().targets[0].enabled, !initial_enabled);

        fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn concurrent_ingest_updates_do_not_overwrite_each_other() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!("rtmp-proxy-polling-{unique}"));
        fs::create_dir(&directory).unwrap();
        let database_path = directory.join("config.sqlite3");
        let (handle, _) = ConfigHandle::open(&database_path).await.unwrap();
        let form: ConfigForm = serde_qs::Config::new()
            .use_form_encoding(true)
            .deserialize_str(
                "chat%5Bkick_client_id%5D=client-id&\
                 chat%5Bkick_client_secret%5D=client-secret&\
                 chat%5Bkick_channel%5D=streamer&action=save",
            )
            .unwrap();
        handle.save_form(form).await.unwrap();

        let youtube = {
            let handle = handle.clone();
            tokio::spawn(async move { handle.set_youtube_polling(true).await.unwrap() })
        };
        let x = {
            let handle = handle.clone();
            tokio::spawn(async move { handle.set_x_webhook(true).await.unwrap() })
        };
        let kick = {
            let handle = handle.clone();
            tokio::spawn(async move { handle.set_kick_webhook(true).await.unwrap() })
        };
        youtube.await.unwrap();
        x.await.unwrap();
        kick.await.unwrap();

        let config = handle.get();
        assert!(config.chat.youtube_polling_enabled);
        assert!(config.chat.x_webhook_enabled);
        assert!(config.chat.kick_webhook_enabled);

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn chat_settings_form_preserves_queue_mode() {
        for enabled in [true, false] {
            let mut config = populated_config();
            config.chat.queue_mode = enabled;
            let form: ConfigForm = serde_qs::Config::new()
                .use_form_encoding(true)
                .deserialize_str("chat%5Btwitch_channel%5D=streamer&action=save")
                .unwrap();

            let updated = config.merge_form(form).unwrap();

            assert_eq!(updated.chat.queue_mode, enabled);
            assert_eq!(updated.chat.twitch_channel.as_deref(), Some("streamer"));
        }
    }

    #[test]
    fn partial_form_update_preserves_every_omitted_field() {
        let form: ConfigForm = serde_qs::Config::new()
            .use_form_encoding(true)
            .deserialize_str("server%5Blisten%5D=127.0.0.1%3A1936&action=save")
            .unwrap();
        let updated = populated_config().merge_form(form).unwrap();

        assert_eq!(updated.server.listen, "127.0.0.1:1936".parse().unwrap());
        assert_eq!(updated.server.api_listen, "10.0.0.1:3000".parse().unwrap());
        assert_eq!(updated.server.test_stream_duration_secs, 15);
        assert_eq!(updated.server.ingest_stream_key, "existing-ingest-key");
        assert_eq!(
            updated
                .event_variables
                .get("discord_webhook")
                .map(|v| v.value.as_str()),
            Some("https://192.0.2.1/hook")
        );
        assert_eq!(updated.targets.len(), 1);
        assert_eq!(updated.targets[0].stream_key, "secret");
        assert_eq!(updated.web_auth.password, "correct horse battery staple");
    }

    #[test]
    fn test_stream_duration_is_configurable() {
        let form: ConfigForm = serde_qs::Config::new()
            .use_form_encoding(true)
            .deserialize_str("server%5Btest_stream_duration_secs%5D=30&action=save")
            .unwrap();
        let updated = populated_config().merge_form(form).unwrap();

        assert_eq!(updated.server.test_stream_duration_secs, 30);
        updated.validate().unwrap();
    }

    #[test]
    fn blank_ingest_stream_key_preserves_existing_key() {
        let form: ConfigForm = serde_qs::Config::new()
            .use_form_encoding(true)
            .deserialize_str("server%5Bingest_stream_key%5D=")
            .unwrap();
        let updated = populated_config().merge_form(form).unwrap();

        assert_eq!(updated.server.ingest_stream_key, "existing-ingest-key");
    }

    #[test]
    fn ingest_stream_key_is_configurable() {
        let form: ConfigForm = serde_qs::Config::new()
            .use_form_encoding(true)
            .deserialize_str("server%5Bingest_stream_key%5D=new-private-key")
            .unwrap();
        let updated = populated_config().merge_form(form).unwrap();

        assert_eq!(updated.server.ingest_stream_key, "new-private-key");
    }

    #[test]
    fn srt_settings_are_configurable() {
        let form: ConfigForm = serde_qs::Config::new()
            .use_form_encoding(true)
            .deserialize_str("server%5Bsrt_listen%5D=127.0.0.1%3A6001&server%5Bsrt_enabled%5D=true")
            .unwrap();
        let updated = populated_config().merge_form(form).unwrap();

        assert_eq!(
            updated.server.srt_listen,
            "127.0.0.1:6001".parse::<SocketAddr>().unwrap()
        );
        assert!(updated.server.srt_enabled);

        let form_disabled: ConfigForm = serde_qs::Config::new()
            .use_form_encoding(true)
            .deserialize_str("server%5Blisten%5D=0.0.0.0%3A1935")
            .unwrap();
        let updated_disabled = populated_config().merge_form(form_disabled).unwrap();
        assert!(!updated_disabled.server.srt_enabled);
    }

    #[test]
    fn unchecked_target_decodes_as_disabled() {
        let form: ConfigForm = serde_qs::Config::new()
            .use_form_encoding(true)
            .deserialize_str(
                "targets%5B0%5D%5Bname%5D=Twitch&\
                 targets%5B0%5D%5Boriginal_index%5D=0&\
                 targets%5B0%5D%5Burl%5D=rtmps%3A%2F%2F192.0.2.3%2Fapp&\
                 targets%5B0%5D%5Bstream_key%5D=secret&action=save",
            )
            .unwrap();
        let updated = populated_config().merge_form(form).unwrap();

        assert!(!updated.targets[0].enabled);
    }

    #[test]
    fn checked_target_decodes_as_enabled() {
        let form: ConfigForm = serde_qs::Config::new()
            .use_form_encoding(true)
            .deserialize_str(
                "targets%5B0%5D%5Bname%5D=Twitch&\
                 targets%5B0%5D%5Boriginal_index%5D=0&\
                 targets%5B0%5D%5Burl%5D=rtmps%3A%2F%2F192.0.2.3%2Fapp&\
                 targets%5B0%5D%5Bstream_key%5D=secret&\
                 targets%5B0%5D%5Benabled%5D=true&action=save",
            )
            .unwrap();
        let updated = populated_config().merge_form(form).unwrap();

        assert!(updated.targets[0].enabled);
        assert_eq!(updated.targets[0].stream_key, "secret");
    }

    #[test]
    fn blank_secret_fields_preserve_existing_secrets() {
        let form: ConfigForm = serde_qs::Config::new()
            .use_form_encoding(true)
            .deserialize_str(
                "targets%5B0%5D%5Bname%5D=Twitch&\
                 targets%5B0%5D%5Boriginal_index%5D=0&\
                 targets%5B0%5D%5Burl%5D=rtmps%3A%2F%2F192.0.2.3%2Fapp&\
                 targets%5B0%5D%5Bstream_key%5D=&action=save",
            )
            .unwrap();
        let updated = populated_config().merge_form(form).unwrap();

        assert_eq!(updated.targets[0].stream_key, "secret");
    }

    #[test]
    fn explicit_clear_removes_server_and_web_auth_secrets() {
        let mut config = populated_config();
        let current_backup_passphrase = "initial-backup-passphrase";
        config.web_auth.backup_passphrase_hash =
            crate::backup::hash_passphrase(current_backup_passphrase).unwrap();
        let form: ConfigForm = serde_qs::Config::new()
            .use_form_encoding(true)
            .deserialize_str(&format!(
                "server[clear_ingest_stream_key]=true&\
                 web_auth[username]=&web_auth[clear_password]=true&\
                 web_auth[clear_overlay_token]=true&\
                 web_auth[current_backup_passphrase]={current_backup_passphrase}&\
                 web_auth[clear_backup_passphrase]=true&action=save"
            ))
            .unwrap();
        let updated = config.merge_form(form).unwrap();

        assert!(updated.server.ingest_stream_key.is_empty());
        assert!(updated.web_auth.password.is_empty());
        assert!(updated.web_auth.overlay_token.is_empty());
        assert!(updated.web_auth.backup_passphrase_hash.is_empty());
        updated.validate().unwrap();
    }

    #[tokio::test]
    async fn event_variables_can_be_saved_updated_and_deleted() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!("rtmp-var-edit-{unique}"));
        fs::create_dir(&directory).unwrap();
        let (handle, _) = ConfigHandle::open(directory.join("config.sqlite3"))
            .await
            .unwrap();
        handle
            .save_event_variable(
                None,
                "discord_live".into(),
                "https://192.0.2.1/hook".into(),
                true,
            )
            .await
            .unwrap();
        // Blank value preserves an existing secret.
        handle
            .save_event_variable(
                Some("discord_live".into()),
                "discord_live".into(),
                String::new(),
                true,
            )
            .await
            .unwrap();
        assert_eq!(
            handle
                .get()
                .event_variables
                .get("discord_live")
                .map(|v| (v.value.as_str(), v.secret)),
            Some(("https://192.0.2.1/hook", true))
        );
        // Once marked secret, a variable cannot be converted back to plain (even with a new value).
        assert!(
            handle
                .save_event_variable(
                    Some("discord_live".into()),
                    "discord_live".into(),
                    "replacement-value".into(),
                    false,
                )
                .await
                .is_err()
        );
        // Plain variable can be created and renamed.
        handle
            .save_event_variable(None, "prefix".into(), "[LIVE]".into(), false)
            .await
            .unwrap();
        handle
            .save_event_variable(
                Some("prefix".into()),
                "tag".into(),
                "[ON AIR]".into(),
                false,
            )
            .await
            .unwrap();
        assert!(!handle.get().event_variables.contains_key("prefix"));
        assert_eq!(
            handle
                .get()
                .event_variables
                .get("tag")
                .map(|v| (v.value.as_str(), v.secret)),
            Some(("[ON AIR]", false))
        );
        assert!(
            handle
                .save_event_variable(None, "invalid-name".into(), "val".into(), false)
                .await
                .is_err()
        );
        handle.delete_event_variable("discord_live").await.unwrap();
        handle.delete_event_variable("tag").await.unwrap();
        assert!(handle.get().event_variables.is_empty());
        drop(handle);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn explicit_clear_removes_x_credentials() {
        let form: ConfigForm = serde_qs::Config::new()
            .use_form_encoding(true)
            .deserialize_str(
                "chat%5Bclear_x_api_key%5D=true&\
                 chat%5Bclear_x_api_secret%5D=true&\
                 chat%5Bclear_x_client_id%5D=true&\
                 chat%5Bclear_x_client_secret%5D=true&action=save",
            )
            .unwrap();
        let updated = populated_config().merge_form(form).unwrap();

        assert!(updated.chat.x_api_key.is_none());
        assert!(updated.chat.x_api_secret.is_none());
        assert!(updated.chat.x_client_id.is_none());
        assert!(updated.chat.x_client_secret.is_none());
    }

    #[test]
    fn explicit_clear_removes_kick_client_secret() {
        let form: ConfigForm = serde_qs::Config::new()
            .use_form_encoding(true)
            .deserialize_str("chat%5Bclear_kick_client_secret%5D=true&action=save")
            .unwrap();
        let updated = populated_config().merge_form(form).unwrap();

        assert!(updated.chat.kick_client_secret.is_none());
    }

    #[test]
    fn enabled_kick_webhooks_do_not_block_saving_incomplete_config() {
        let mut config = AppConfig::default();
        config.chat.kick_webhook_enabled = true;
        config.validate().unwrap();
    }

    #[test]
    fn kick_channel_is_normalized_from_the_settings_form() {
        let form: ConfigForm = serde_qs::Config::new()
            .use_form_encoding(true)
            .deserialize_str("chat%5Bkick_channel%5D=Streamer_Name&action=save")
            .unwrap();
        let updated = populated_config().merge_form(form).unwrap();

        assert_eq!(updated.chat.kick_channel.as_deref(), Some("streamer_name"));
    }

    #[test]
    fn blank_web_and_chat_secrets_preserve_existing_credentials() {
        let form: ConfigForm = serde_qs::Config::new()
            .use_form_encoding(true)
            .deserialize_str(
                "web_auth%5Busername%5D=operator&web_auth%5Bpassword%5D=&\
                 chat%5Btwitch_channel%5D=streamer&\
                 chat%5Byoutube_api_key%5D=&chat%5Bqueue_capacity%5D=250&action=save",
            )
            .unwrap();
        let updated = populated_config().merge_form(form).unwrap();

        assert_eq!(updated.web_auth.password, "correct horse battery staple");
        assert_eq!(updated.chat.twitch_channel.as_deref(), Some("streamer"));
        assert_eq!(
            updated.chat.youtube_api_key.as_deref(),
            Some("youtube-api-key")
        );
        assert_eq!(updated.chat.x_api_secret.as_deref(), Some("x-api-secret"));
        assert_eq!(updated.chat.queue_capacity, 250);
    }

    #[test]
    fn pomodoro_settings_are_configurable_and_capped_at_45_minutes() {
        let form: ConfigForm = serde_qs::Config::new()
            .use_form_encoding(true)
            .deserialize_str(
                "chat%5Bpomodoro_minutes%5D=30&chat%5Bpomodoro_message%5D=Deep+work&action=save",
            )
            .unwrap();
        let updated = populated_config().merge_form(form).unwrap();
        assert_eq!(updated.chat.pomodoro_minutes, 30);
        assert_eq!(updated.chat.pomodoro_message, "Deep work");
        updated.validate().unwrap();

        let mut too_long = populated_config();
        too_long.chat.pomodoro_minutes = 46;
        assert!(too_long.validate().is_err());

        let form: ConfigForm = serde_qs::Config::new()
            .use_form_encoding(true)
            .deserialize_str("server%5Blisten%5D=127.0.0.1%3A1936&action=save")
            .unwrap();
        let preserved = populated_config().merge_form(form).unwrap();
        assert_eq!(preserved.chat.pomodoro_minutes, 25);
        assert!(!preserved.chat.pomodoro_message.is_empty());
    }

    #[test]
    fn query_mode_does_not_decode_browser_form_keys() {
        let form: ConfigForm =
            serde_qs::from_str("server%5Blisten%5D=127.0.0.1%3A1936&action=save").unwrap();

        assert!(form.server.is_none());
        assert!(form.is_empty());
    }

    #[test]
    fn add_target_action_is_not_empty_when_no_targets_exist() {
        let form: ConfigForm = serde_qs::Config::new()
            .use_form_encoding(true)
            .deserialize_str("return_to=%2Ftargets&action=add_target")
            .unwrap();

        assert!(!form.is_empty());

        let empty_config = AppConfig::default();
        assert!(empty_config.targets.is_empty());
        let updated = empty_config.merge_form(form).unwrap();
        assert_eq!(updated.targets.len(), 1);
        assert_eq!(updated.targets[0].name, "New Target");
        assert!(!updated.targets[0].enabled);
        updated.validate().unwrap();
    }

    #[test]
    fn exported_config_json_can_be_imported_without_losing_secrets() {
        let original = populated_config();
        let json = serde_json::to_vec_pretty(&original).unwrap();
        let imported = AppConfig::parse_imported(&json).unwrap();

        assert_eq!(imported.server.api_listen, original.server.api_listen);
        assert_eq!(imported.event_variables, original.event_variables);
        assert_eq!(imported.targets[0].stream_key, "secret");
        assert!(imported.targets[0].enabled);
    }

    #[test]
    fn redacted_event_variables_preserve_plain_values_and_restore_secrets() {
        let original = AppConfig {
            event_variables: populated_config().event_variables,
            ..AppConfig::default()
        };
        let mut exported = original.redacted();
        assert_eq!(
            exported
                .event_variables
                .get("discord_webhook")
                .map(|v| (v.value.as_str(), v.secret)),
            Some(("", true))
        );
        assert_eq!(
            exported
                .event_variables
                .get("channel_name")
                .map(|v| (v.value.as_str(), v.secret)),
            Some(("streamer", false))
        );
        exported.event_variables.insert(
            "other_secret".into(),
            EventVariable {
                value: String::new(),
                secret: true,
            },
        );
        let restored = restore_redacted_secrets(&original, exported.clone());
        assert_eq!(restored.event_variables, original.event_variables);
        let imported_elsewhere = restore_redacted_secrets(&AppConfig::default(), exported);
        assert_eq!(imported_elsewhere.event_variables.len(), 1);
        assert!(
            imported_elsewhere
                .event_variables
                .contains_key("channel_name")
        );
        imported_elsewhere.validate().unwrap();
    }

    #[test]
    fn import_rejects_incomplete_or_invalid_configs() {
        let incomplete = br#"{"server": {}, "targets": []}"#;
        assert!(
            AppConfig::parse_imported(incomplete)
                .unwrap_err()
                .to_string()
                .contains("web_auth")
        );

        let invalid_target = br#"{
            "server": {},
            "web_auth": {},
            "chat": {},
            "targets": [{
                "name": "Twitch",
                "url": "https://example.test/app",
                "stream_key": "secret",
                "public_url": null,
                "enabled": true
            }]
        }"#;
        assert!(
            AppConfig::parse_imported(invalid_target)
                .unwrap_err()
                .to_string()
                .contains("scheme")
        );
    }

    #[tokio::test]
    async fn export_and_import_round_trip_includes_automations_and_media() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let src_dir = std::env::temp_dir().join(format!("rtmp-proxy-export-src-{unique}"));
        let dst_dir = std::env::temp_dir().join(format!("rtmp-proxy-export-dst-{unique}"));
        fs::create_dir(&src_dir).unwrap();
        fs::create_dir(&dst_dir).unwrap();

        let (src_handle, _) = ConfigHandle::open(src_dir.join("config.sqlite3"))
            .await
            .unwrap();
        let form: ConfigForm = serde_qs::Config::new()
            .use_form_encoding(true)
            .deserialize_str("server%5Btest_stream_duration_secs%5D=33&action=save")
            .unwrap();
        src_handle.save_form(form).await.unwrap();

        automations::save(
            src_handle.database(),
            None,
            AutomationDefinition {
                name: "Shoutout".into(),
                trigger: automations::AutomationTrigger::Chat,
                pattern: "^!so\\s+(?<user>\\w+)$".into(),
                script: "let out = \"Hi \" + captures[\"user\"];".into(),
                enabled: true,
                consume: true,
            },
        )
        .await
        .unwrap();
        automations::save(
            src_handle.database(),
            None,
            AutomationDefinition {
                name: "Sub hook".into(),
                trigger: automations::AutomationTrigger::Webhook,
                pattern: "sub".into(),
                script: "let out = webhook.event_type;".into(),
                enabled: false,
                consume: false,
            },
        )
        .await
        .unwrap();

        automations::alerts::upload(src_handle.database(), "cheer.gif".into(), b"GIF89acheer")
            .await
            .unwrap();
        automations::alerts::set_allow_repeats(src_handle.database(), "cheer.gif", false)
            .await
            .unwrap();

        let exported_json = src_handle.export_json().await.unwrap();
        let parsed: ConfigExport = serde_json::from_str(&exported_json).unwrap();
        assert_eq!(parsed.automations.len(), 2);
        assert_eq!(parsed.media.len(), 1);
        assert_eq!(parsed.media[0].name, "cheer.gif");
        assert!(!parsed.media[0].allow_repeats);

        let (dst_handle, _) = ConfigHandle::open(dst_dir.join("config.sqlite3"))
            .await
            .unwrap();
        let outcome = dst_handle.import(exported_json.as_bytes()).await.unwrap();
        assert!(outcome.changed);
        assert!(outcome.automations_changed);
        assert!(outcome.media_changed);
        assert_eq!(dst_handle.get().server.test_stream_duration_secs, 33);

        let restored_automations = automations::export_all(dst_handle.database())
            .await
            .unwrap();
        assert_eq!(restored_automations, parsed.automations);

        let restored_media = automations::alerts::get(dst_handle.database(), "cheer.gif")
            .await
            .unwrap();
        assert_eq!(restored_media.content_type, "image/gif");
        assert!(!restored_media.allow_repeats);
        assert_eq!(restored_media.data, parsed.media[0].data);

        // Legacy JSON without `automations` or `media` keys leaves existing ones untouched.
        let mut legacy = (*dst_handle.get()).clone();
        legacy.server.test_stream_duration_secs = 44;
        let legacy_outcome = dst_handle
            .import(&serde_json::to_vec(&legacy).unwrap())
            .await
            .unwrap();
        assert!(legacy_outcome.changed);
        assert!(!legacy_outcome.automations_changed);
        assert!(!legacy_outcome.media_changed);
        assert_eq!(
            automations::export_all(dst_handle.database())
                .await
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            automations::alerts::list(dst_handle.database())
                .await
                .unwrap()
                .len(),
            1
        );

        // Invalid media or automation rejects the whole import without partial writes.
        let mut bad_bundle = parsed.clone();
        bad_bundle.config.server.test_stream_duration_secs = 55;
        bad_bundle.media.push(ExportedMedia {
            name: "bad.html".into(),
            content_type: "text/html".into(),
            data: base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                b"<script>alert(1)</script>",
            ),
            allow_repeats: true,
        });
        assert!(
            dst_handle
                .import(&serde_json::to_vec(&bad_bundle).unwrap())
                .await
                .is_err()
        );
        assert_eq!(dst_handle.get().server.test_stream_duration_secs, 44);
        assert_eq!(
            automations::alerts::list(dst_handle.database())
                .await
                .unwrap()
                .len(),
            1
        );

        fs::remove_dir_all(src_dir).unwrap();
        fs::remove_dir_all(dst_dir).unwrap();
    }

    #[test]
    fn plan_backup_passphrase_update_skips_blocking_work_for_ordinary_saves() {
        let existing_hash = "existing-salt:existing-hash";

        let blank_with_existing = WebAuthForm {
            backup_passphrase: Some(String::new()),
            ..WebAuthForm::default()
        };
        let plan = BackupPassphraseUpdate::plan(existing_hash, &blank_with_existing);
        assert_eq!(plan, BackupPassphraseUpdate::Keep(existing_hash.to_owned()));
        assert!(!plan.requires_blocking_kdf());

        let omitted_with_existing = WebAuthForm::default();
        let plan = BackupPassphraseUpdate::plan(existing_hash, &omitted_with_existing);
        assert_eq!(plan, BackupPassphraseUpdate::Keep(existing_hash.to_owned()));
        assert!(!plan.requires_blocking_kdf());

        let clear_without_existing = WebAuthForm {
            clear_backup_passphrase: true,
            backup_passphrase: Some("ignored-when-clearing".to_owned()),
            ..WebAuthForm::default()
        };
        let plan = BackupPassphraseUpdate::plan("", &clear_without_existing);
        assert_eq!(plan, BackupPassphraseUpdate::Clear);
        assert!(!plan.requires_blocking_kdf());

        let blank_without_existing = WebAuthForm {
            backup_passphrase: Some(String::new()),
            ..WebAuthForm::default()
        };
        let plan = BackupPassphraseUpdate::plan("", &blank_without_existing);
        assert_eq!(plan, BackupPassphraseUpdate::Clear);
        assert!(!plan.requires_blocking_kdf());

        let set_initial = WebAuthForm {
            backup_passphrase: Some("initial-valid-passphrase".to_owned()),
            ..WebAuthForm::default()
        };
        let plan = BackupPassphraseUpdate::plan("", &set_initial);
        assert!(matches!(plan, BackupPassphraseUpdate::HashNew { .. }));
        assert!(plan.requires_blocking_kdf());

        let clear_with_existing = WebAuthForm {
            current_backup_passphrase: Some("current-passphrase".to_owned()),
            backup_passphrase: Some("ignored-when-clearing".to_owned()),
            clear_backup_passphrase: true,
            ..WebAuthForm::default()
        };
        let plan = BackupPassphraseUpdate::plan(existing_hash, &clear_with_existing);
        assert!(matches!(
            plan,
            BackupPassphraseUpdate::VerifyAndClear { .. }
        ));
        assert!(plan.requires_blocking_kdf());

        let rotate_with_existing = WebAuthForm {
            current_backup_passphrase: Some("current-passphrase".to_owned()),
            backup_passphrase: Some("replacement-valid-passphrase".to_owned()),
            ..WebAuthForm::default()
        };
        let plan = BackupPassphraseUpdate::plan(existing_hash, &rotate_with_existing);
        assert!(matches!(
            plan,
            BackupPassphraseUpdate::VerifyAndHashNew { .. }
        ));
        assert!(plan.requires_blocking_kdf());
    }

    #[tokio::test]
    async fn save_form_preserves_backup_passphrase_semantics_and_persists() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!("rtmp-proxy-kdf-semantics-{unique}"));
        fs::create_dir(&directory).unwrap();
        let database_path = directory.join("config.sqlite3");
        let (handle, _) = ConfigHandle::open(&database_path).await.unwrap();

        // Clearing when empty is a no-op.
        let (_, changed, _) = handle
            .save_form(ConfigForm {
                web_auth: Some(WebAuthForm {
                    clear_backup_passphrase: true,
                    ..WebAuthForm::default()
                }),
                ..ConfigForm::default()
            })
            .await
            .unwrap();
        assert!(!changed);
        assert!(handle.get().web_auth.backup_passphrase_hash.is_empty());

        // Set initial passphrase.
        let (saved, changed, _) = handle
            .save_form(ConfigForm {
                web_auth: Some(WebAuthForm {
                    backup_passphrase: Some("initial-backup-passphrase".to_owned()),
                    ..WebAuthForm::default()
                }),
                ..ConfigForm::default()
            })
            .await
            .unwrap();
        assert!(changed);
        let initial_hash = saved.web_auth.backup_passphrase_hash.clone();
        assert!(crate::backup::verify_passphrase(
            &initial_hash,
            "initial-backup-passphrase"
        ));

        // Blank submission preserves existing hash without changes.
        let (saved, changed, _) = handle
            .save_form(ConfigForm {
                web_auth: Some(WebAuthForm {
                    backup_passphrase: Some(String::new()),
                    ..WebAuthForm::default()
                }),
                ..ConfigForm::default()
            })
            .await
            .unwrap();
        assert!(!changed);
        assert_eq!(saved.web_auth.backup_passphrase_hash, initial_hash);

        // Incorrect current passphrase fails and leaves config unchanged.
        assert!(
            handle
                .save_form(ConfigForm {
                    web_auth: Some(WebAuthForm {
                        current_backup_passphrase: Some("wrong-passphrase".to_owned()),
                        backup_passphrase: Some("rotated-backup-passphrase".to_owned()),
                        ..WebAuthForm::default()
                    }),
                    ..ConfigForm::default()
                })
                .await
                .is_err()
        );
        assert_eq!(handle.get().web_auth.backup_passphrase_hash, initial_hash);

        // Too-short replacement fails even with correct current passphrase.
        assert!(
            handle
                .save_form(ConfigForm {
                    web_auth: Some(WebAuthForm {
                        current_backup_passphrase: Some("initial-backup-passphrase".to_owned()),
                        backup_passphrase: Some("short".to_owned()),
                        ..WebAuthForm::default()
                    }),
                    ..ConfigForm::default()
                })
                .await
                .is_err()
        );
        assert_eq!(handle.get().web_auth.backup_passphrase_hash, initial_hash);

        // Valid rotation persists and reloads from SQLite.
        let (saved, changed, _) = handle
            .save_form(ConfigForm {
                web_auth: Some(WebAuthForm {
                    current_backup_passphrase: Some("initial-backup-passphrase".to_owned()),
                    backup_passphrase: Some("rotated-backup-passphrase".to_owned()),
                    ..WebAuthForm::default()
                }),
                ..ConfigForm::default()
            })
            .await
            .unwrap();
        assert!(changed);
        assert_ne!(saved.web_auth.backup_passphrase_hash, initial_hash);

        let (_, reloaded) = ConfigStore::open(&database_path).await.unwrap();
        assert!(crate::backup::verify_passphrase(
            &reloaded.web_auth.backup_passphrase_hash,
            "rotated-backup-passphrase"
        ));
        assert!(!crate::backup::verify_passphrase(
            &reloaded.web_auth.backup_passphrase_hash,
            "initial-backup-passphrase"
        ));

        // Clearing with wrong current passphrase fails.
        assert!(
            handle
                .save_form(ConfigForm {
                    web_auth: Some(WebAuthForm {
                        current_backup_passphrase: Some("initial-backup-passphrase".to_owned()),
                        clear_backup_passphrase: true,
                        ..WebAuthForm::default()
                    }),
                    ..ConfigForm::default()
                })
                .await
                .is_err()
        );

        // Clearing with correct current passphrase persists empty hash.
        let (cleared, changed, _) = handle
            .save_form(ConfigForm {
                web_auth: Some(WebAuthForm {
                    current_backup_passphrase: Some("rotated-backup-passphrase".to_owned()),
                    clear_backup_passphrase: true,
                    ..WebAuthForm::default()
                }),
                ..ConfigForm::default()
            })
            .await
            .unwrap();
        assert!(changed);
        assert!(cleared.web_auth.backup_passphrase_hash.is_empty());

        let (_, reloaded) = ConfigStore::open(&database_path).await.unwrap();
        assert!(reloaded.web_auth.backup_passphrase_hash.is_empty());

        fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn save_form_offloads_passphrase_kdf_off_single_worker_runtime() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!("rtmp-proxy-kdf-offload-{unique}"));
        fs::create_dir(&directory).unwrap();
        let database_path = directory.join("config.sqlite3");
        let (handle, _) = ConfigHandle::open(&database_path).await.unwrap();

        handle
            .save_form(ConfigForm {
                web_auth: Some(WebAuthForm {
                    backup_passphrase: Some("initial-offload-passphrase".to_owned()),
                    ..WebAuthForm::default()
                }),
                ..ConfigForm::default()
            })
            .await
            .unwrap();

        let (stop_tx, mut stop_rx) = watch::channel(false);
        let monitor = tokio::spawn(async move {
            let mut ticks = 0_u32;
            loop {
                tokio::select! {
                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() {
                            break;
                        }
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_millis(5)) => {
                        ticks += 1;
                    }
                }
            }
            ticks
        });

        tokio::task::yield_now().await;
        let (saved, changed, _) = handle
            .save_form(ConfigForm {
                web_auth: Some(WebAuthForm {
                    current_backup_passphrase: Some("initial-offload-passphrase".to_owned()),
                    backup_passphrase: Some("rotated-offload-passphrase".to_owned()),
                    ..WebAuthForm::default()
                }),
                ..ConfigForm::default()
            })
            .await
            .unwrap();
        let _ = stop_tx.send(true);
        let ticks = monitor.await.unwrap();

        assert!(changed);
        assert!(crate::backup::verify_passphrase(
            &saved.web_auth.backup_passphrase_hash,
            "rotated-offload-passphrase"
        ));
        assert!(
            ticks >= 2,
            "expected single-worker timer to tick concurrently during passphrase KDF, got {ticks} ticks"
        );

        fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn save_form_serializes_concurrent_passphrase_and_ordinary_updates() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!("rtmp-proxy-kdf-serial-{unique}"));
        fs::create_dir(&directory).unwrap();
        let database_path = directory.join("config.sqlite3");
        let (handle, _) = ConfigHandle::open(&database_path).await.unwrap();

        handle
            .save_form(ConfigForm {
                web_auth: Some(WebAuthForm {
                    backup_passphrase: Some("serial-passphrase-one".to_owned()),
                    ..WebAuthForm::default()
                }),
                ..ConfigForm::default()
            })
            .await
            .unwrap();

        let rotate_handle = handle.clone();
        let ordinary_handle = handle.clone();
        let (rotate_res, ordinary_res) = tokio::join!(
            rotate_handle.save_form(ConfigForm {
                web_auth: Some(WebAuthForm {
                    current_backup_passphrase: Some("serial-passphrase-one".to_owned()),
                    backup_passphrase: Some("serial-passphrase-two".to_owned()),
                    ..WebAuthForm::default()
                }),
                ..ConfigForm::default()
            }),
            ordinary_handle.save_form(ConfigForm {
                server: Some(ServerForm {
                    test_stream_duration_secs: Some(42),
                    ..ServerForm::default()
                }),
                ..ConfigForm::default()
            }),
        );

        rotate_res.unwrap();
        ordinary_res.unwrap();

        let final_config = handle.get();
        assert_eq!(final_config.server.test_stream_duration_secs, 42);
        assert!(crate::backup::verify_passphrase(
            &final_config.web_auth.backup_passphrase_hash,
            "serial-passphrase-two"
        ));

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn typed_targets_redact_restore_and_overlay_chat_settings() {
        let mut config = AppConfig::default();
        let form: ConfigForm = serde_qs::Config::new()
            .use_form_encoding(true)
            .deserialize_str("action=add_target%3Atwitch")
            .unwrap();
        config = config.merge_form(form).unwrap();
        assert_eq!(config.targets.len(), 1);
        assert_eq!(
            config.targets[0].platform.kind(),
            TargetPlatformKind::Twitch
        );
        assert!(!config.targets[0].id.is_empty());

        let update_form: ConfigForm = serde_qs::Config::new()
            .use_form_encoding(true)
            .deserialize_str(
                "targets%5B0%5D%5Boriginal_index%5D=0&\
                 targets%5B0%5D%5Bname%5D=MyTwitch&\
                 targets%5B0%5D%5Burl%5D=rtmp%3A%2F%2Flive.twitch.tv%2Fapp%2F&\
                 targets%5B0%5D%5Bstream_key%5D=live_secret&\
                 targets%5B0%5D%5Bplatform%5D%5Btype%5D=twitch&\
                 targets%5B0%5D%5Bplatform%5D%5Bchannel%5D=%23MyChannel&\
                 targets%5B0%5D%5Bplatform%5D%5Bclient_id%5D=cid-123&\
                 targets%5B0%5D%5Bplatform%5D%5Bclient_secret%5D=csec-456&\
                 action=save",
            )
            .unwrap();
        config = config.merge_form(update_form).unwrap();
        assert_eq!(
            config.targets[0].public_url.as_deref(),
            Some("https://twitch.tv/mychannel")
        );
        assert_eq!(
            config.effective_chat_settings().twitch_channel.as_deref(),
            Some("mychannel")
        );

        let redacted = config.redacted();
        assert_eq!(redacted.targets[0].stream_key, "");
        assert!(redacted.targets[0].platform.oauth_credentials().is_none());

        let restored = restore_redacted_secrets(&config, redacted);
        assert_eq!(restored.targets[0].stream_key, "live_secret");
        assert_eq!(
            restored.targets[0].platform.oauth_credentials(),
            Some(("cid-123", "csec-456"))
        );
    }

    #[test]
    fn public_base_url_validation_and_oauth_redirect_uri() {
        let mut config = AppConfig::default();
        assert_eq!(
            config.server.oauth_redirect_uri(),
            "http://localhost:3000/api/oauth/callback"
        );

        config.server.public_base_url = Some("https://stream.example.com/".into());
        assert_eq!(
            config.server.oauth_redirect_uri(),
            "https://stream.example.com/api/oauth/callback"
        );
    }

    #[test]
    fn settings_save_preserves_legacy_chat_platform_fields_when_omitted() {
        let mut config = AppConfig::default();
        config.chat.kick_webhook_enabled = true;
        config.chat.kick_client_id = Some("kick-cid".into());
        config.chat.kick_client_secret = Some("kick-csec".into());
        config.chat.kick_channel = Some("mychannel".into());
        config.chat.twitch_channel = Some("twitchchan".into());
        config.chat.youtube_channel_id = Some("UC1234567890123456789012".into());
        config.chat.youtube_adaptive_polling = true;

        // Saving /settings submits server[public_base_url] and chat[spam_window_secs],
        // without the legacy per-platform chat fields that moved to Targets.
        let form: ConfigForm = serde_qs::Config::new()
            .use_form_encoding(true)
            .deserialize_str(
                "server%5Bpublic_base_url%5D=https%3A%2F%2Fstream.example.com&\
                 chat%5Bspam_window_secs%5D=15&action=save",
            )
            .unwrap();
        let updated = config.merge_form(form).unwrap();
        assert_eq!(
            updated.server.public_base_url.as_deref(),
            Some("https://stream.example.com")
        );
        assert_eq!(updated.chat.spam_window_secs, 15);
        assert!(updated.chat.kick_webhook_enabled);
        assert_eq!(updated.chat.kick_client_id.as_deref(), Some("kick-cid"));
        assert_eq!(updated.chat.kick_channel.as_deref(), Some("mychannel"));
        assert_eq!(updated.chat.twitch_channel.as_deref(), Some("twitchchan"));
        assert_eq!(
            updated.chat.youtube_channel_id.as_deref(),
            Some("UC1234567890123456789012")
        );
        assert!(updated.chat.youtube_adaptive_polling);
    }

    #[test]
    fn platform_defaults_auto_derive_and_respect_overrides() {
        let mut config = AppConfig::default();
        let add_twitch: ConfigForm = serde_qs::Config::new()
            .use_form_encoding(true)
            .deserialize_str("action=add_target%3Atwitch")
            .unwrap();
        config = config.merge_form(add_twitch).unwrap();

        // Clearing name and url on a Twitch target falls back to platform defaults;
        // setting channel derives public_url.
        let save_1: ConfigForm = serde_qs::Config::new()
            .use_form_encoding(true)
            .deserialize_str(
                "targets%5B0%5D%5Boriginal_index%5D=0&\
                 targets%5B0%5D%5Bname%5D=&\
                 targets%5B0%5D%5Burl%5D=&\
                 targets%5B0%5D%5Bplatform%5D%5Btype%5D=twitch&\
                 targets%5B0%5D%5Bplatform%5D%5Bchannel%5D=first_chan&\
                 action=save",
            )
            .unwrap();
        config = config.merge_form(save_1).unwrap();
        assert_eq!(config.targets[0].name, "Twitch");
        assert_eq!(config.targets[0].url, "rtmp://live.twitch.tv/app/");
        assert_eq!(
            config.targets[0].public_url.as_deref(),
            Some("https://twitch.tv/first_chan")
        );

        // Changing the channel updates an auto-derived public_url automatically.
        let save_2: ConfigForm = serde_qs::Config::new()
            .use_form_encoding(true)
            .deserialize_str(
                "targets%5B0%5D%5Boriginal_index%5D=0&\
                 targets%5B0%5D%5Bname%5D=CustomTwitch&\
                 targets%5B0%5D%5Burl%5D=rtmp%3A%2F%2Flive.twitch.tv%2Fapp%2F&\
                 targets%5B0%5D%5Bpublic_url%5D=https%3A%2F%2Ftwitch.tv%2Ffirst_chan&\
                 targets%5B0%5D%5Bplatform%5D%5Btype%5D=twitch&\
                 targets%5B0%5D%5Bplatform%5D%5Bchannel%5D=second_chan&\
                 action=save",
            )
            .unwrap();
        config = config.merge_form(save_2).unwrap();
        assert_eq!(config.targets[0].name, "CustomTwitch");
        assert_eq!(
            config.targets[0].public_url.as_deref(),
            Some("https://twitch.tv/second_chan")
        );

        // YouTube derives public_url from handle, channel ID, or video ID.
        let yt_handle = TargetPlatform::YouTube {
            client_id: None,
            client_secret: None,
            api_key: None,
            live_chat_id: None,
            video_id: None,
            channel_id: Some("@streamer".into()),
            min_poll_interval_secs: 5,
            adaptive_polling: true,
            polling_enabled: false,
        };
        assert_eq!(
            yt_handle.default_public_url().as_deref(),
            Some("https://youtube.com/@streamer")
        );
        let yt_uc = TargetPlatform::YouTube {
            client_id: None,
            client_secret: None,
            api_key: None,
            live_chat_id: None,
            video_id: None,
            channel_id: Some("UCRs5BtvLv1NkOWxLupTIVYw".into()),
            min_poll_interval_secs: 5,
            adaptive_polling: true,
            polling_enabled: false,
        };
        assert_eq!(
            yt_uc.default_public_url().as_deref(),
            Some("https://youtube.com/channel/UCRs5BtvLv1NkOWxLupTIVYw")
        );

        // YouTube form round-trip (type=youtube) and removal work cleanly.
        let mut yt_cfg = AppConfig::default();
        let add_yt: ConfigForm = serde_qs::Config::new()
            .use_form_encoding(true)
            .deserialize_str("action=add_target%3Ayoutube")
            .unwrap();
        yt_cfg = yt_cfg.merge_form(add_yt).unwrap();
        assert_eq!(yt_cfg.targets.len(), 1);
        let remove_yt: ConfigForm = serde_qs::Config::new()
            .use_form_encoding(true)
            .deserialize_str(
                "targets%5B0%5D%5Boriginal_index%5D=0&\
                 targets%5B0%5D%5Bname%5D=YouTube+Live&\
                 targets%5B0%5D%5Burl%5D=rtmp%3A%2F%2Fa.rtmp.youtube.com%2Flive2%2F&\
                 targets%5B0%5D%5Bplatform%5D%5Btype%5D=youtube&\
                 action=remove_target%3A0",
            )
            .unwrap();
        yt_cfg = yt_cfg.merge_form(remove_yt).unwrap();
        assert!(yt_cfg.targets.is_empty());
    }

    #[tokio::test]
    async fn target_groups_enable_disable_and_preserve_individual_target_state() {
        let dir = std::env::temp_dir().join(format!("rtmp-target-groups-{}", generate_target_id()));
        fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("config.sqlite3");
        let (handle, _) = ConfigHandle::open(&config_path).await.unwrap();

        // Add two targets in a group and one ungrouped target.
        let (cfg, _, _) = handle.add_target(TargetPlatformKind::Twitch).await.unwrap();
        let t1_id = cfg.targets[0].id.clone();
        let (cfg, _, _) = handle
            .add_target(TargetPlatformKind::YouTube)
            .await
            .unwrap();
        let t2_id = cfg.targets[1].id.clone();
        let (cfg, _, _) = handle
            .add_target(TargetPlatformKind::Generic)
            .await
            .unwrap();
        let t3_id = cfg.targets[2].id.clone();

        // Give the generic target a valid URL so it can be enabled.
        let mut updated = (*cfg).clone();
        updated.targets[2].url = "rtmp://192.0.2.10/live".into();
        handle.store.save(&updated).await.unwrap();
        handle.current.send_replace(Arc::new(updated));

        // Enable target 1 and target 3 individually; leave target 2 disabled.
        handle.set_target_enabled(0, None, true).await.unwrap();
        handle.set_target_enabled(2, None, true).await.unwrap();

        // Create a group, rename it, and assign targets 1 and 2 to it.
        let (cfg, _, _) = handle.add_target_group(Some("Primary")).await.unwrap();
        let group_id = cfg.target_groups[0].id.clone();
        assert_eq!(cfg.target_groups[0].name, "Primary");
        assert!(cfg.target_groups[0].enabled);

        handle
            .rename_target_group(&group_id, "Main Platforms")
            .await
            .unwrap();
        handle
            .set_target_group(&t1_id, Some(&group_id))
            .await
            .unwrap();
        let (cfg, _, _) = handle
            .set_target_group(&t2_id, Some(&group_id))
            .await
            .unwrap();

        // With group enabled: t1 (enabled) and t3 (ungrouped, enabled) are active; t2 (disabled) is not.
        let active_ids: Vec<String> = cfg
            .effective_enabled_targets()
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(active_ids, vec![t1_id.clone(), t3_id.clone()]);

        // Disabling the group disables t1 effectively without mutating t1.enabled.
        let (cfg, _, _) = handle
            .set_target_group_enabled(&group_id, false)
            .await
            .unwrap();
        assert!(cfg.targets[0].enabled);
        assert!(!cfg.is_target_effectively_enabled(&cfg.targets[0]));
        assert!(cfg.is_target_effectively_enabled(&cfg.targets[2]));
        let active_ids: Vec<String> = cfg
            .effective_enabled_targets()
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(active_ids, vec![t3_id.clone()]);

        // Individual target toggles still work while the group is disabled.
        let (cfg, _, _) = handle.set_target_enabled(1, None, true).await.unwrap();
        assert!(cfg.targets[1].enabled);
        assert!(!cfg.is_target_effectively_enabled(&cfg.targets[1]));

        // Re-enabling the group activates both individually-enabled targets in it.
        let (cfg, _, _) = handle
            .set_target_group_enabled(&group_id, true)
            .await
            .unwrap();
        let active_ids: Vec<String> = cfg
            .effective_enabled_targets()
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(active_ids, vec![t1_id, t2_id, t3_id]);

        // Removing the group ungroups its targets without deleting them.
        let (cfg, _, _) = handle.remove_target_group(&group_id).await.unwrap();
        assert!(cfg.target_groups.is_empty());
        assert_eq!(cfg.targets.len(), 3);
        assert!(cfg.targets.iter().all(|t| t.group_id.is_none()));

        let _ = fs::remove_dir_all(dir);
    }
}
