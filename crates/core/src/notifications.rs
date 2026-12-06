use crate::config::TargetConfig;
use crate::util::{now_unix_ms, now_unix_secs};
use anyhow::{Context, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::Duration;
use tokio::sync::watch;

pub const MAX_NOTIFICATION_RULES: usize = 20;
const DELIVERY_LOG_LIMIT: usize = 100;
const DAY_SECONDS: u64 = 86_400;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationTrigger {
    StreamStarted,
    StreamInactive,
}

impl NotificationTrigger {
    pub fn label(self) -> &'static str {
        match self {
            Self::StreamStarted => "Stream started",
            Self::StreamInactive => "Stream inactive",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationFormat {
    Discord,
    Json,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct NotificationRule {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub trigger: NotificationTrigger,
    pub inactive_days: u16,
    pub repeat_daily: bool,
    pub format: NotificationFormat,
    pub webhook_url: Option<String>,
    pub message: String,
}

impl NotificationRule {
    pub(crate) fn new() -> Result<Self> {
        let mut bytes = [0; 16];
        aws_lc_rs::rand::fill(&mut bytes).context("Failed to generate notification rule ID")?;
        Ok(Self {
            id: format!("{:032x}", u128::from_be_bytes(bytes)),
            name: "New notification".into(),
            enabled: false,
            trigger: NotificationTrigger::StreamStarted,
            inactive_days: 7,
            repeat_daily: false,
            format: NotificationFormat::Discord,
            webhook_url: None,
            message: String::new(),
        })
    }

    pub async fn send_test(
        &self,
        log: &NotificationLog,
        client: &Client,
        targets: &[TargetConfig],
    ) -> Result<()> {
        let now = now_unix_secs();
        let event = match self.trigger {
            NotificationTrigger::StreamStarted => NotificationEvent::StreamStarted {
                targets: targets
                    .iter()
                    .filter(|target| target.enabled)
                    .map(WatchTarget::from)
                    .collect(),
            },
            NotificationTrigger::StreamInactive => NotificationEvent::StreamInactive {
                days: u64::from(self.inactive_days),
                last_ended_at: now.saturating_sub(u64::from(self.inactive_days) * DAY_SECONDS),
            },
        };
        log.deliver(self, client, &event, now, true).await
    }

    async fn send(
        &self,
        url: &str,
        client: &Client,
        event: &NotificationEvent,
        now: u64,
        test: bool,
    ) -> Result<()> {
        let response = client
            .post(url)
            .timeout(Duration::from_secs(10))
            .json(&self.payload(event, now, test))
            .send()
            .await
            .map_err(|error| error.without_url())
            .context("Webhook request failed")?;
        anyhow::ensure!(
            response.status().is_success(),
            "Webhook returned HTTP {}",
            response.status()
        );
        Ok(())
    }

    fn payload(&self, event: &NotificationEvent, now: u64, test: bool) -> serde_json::Value {
        let message = if self.message.trim().is_empty() {
            match event {
                NotificationEvent::StreamStarted { .. } => "Stream is live!".into(),
                NotificationEvent::StreamInactive { days, .. } => {
                    let unit = if *days == 1 { "day" } else { "days" };
                    format!("It has been {days} {unit} since the last stream ended.")
                }
            }
        } else {
            match event {
                NotificationEvent::StreamStarted { .. } => self.message.clone(),
                NotificationEvent::StreamInactive { days, .. } => {
                    self.message.replace("{days}", &days.to_string())
                }
            }
        };
        match self.format {
            NotificationFormat::Discord => {
                let content = if test {
                    format!("[Test] {message}")
                } else {
                    message
                };
                let mut payload = serde_json::json!({
                    "content": content.chars().take(2000).collect::<String>(),
                    "allowed_mentions": { "parse": [] },
                });
                if let NotificationEvent::StreamStarted { targets } = event {
                    let links = targets
                        .iter()
                        .filter_map(WatchTarget::discord_link)
                        .collect::<Vec<_>>()
                        .join("\n");
                    if !links.is_empty() {
                        payload["embeds"] = serde_json::json!([{
                            "title": "Watch live",
                            "description": links.chars().take(4096).collect::<String>(),
                        }]);
                    }
                }
                payload
            }
            NotificationFormat::Json => match event {
                NotificationEvent::StreamStarted { targets } => serde_json::json!({
                    "event": "stream.started",
                    "message": message,
                    "timestamp": now,
                    "test": test,
                    "targets": targets.iter().map(|target| &target.name).collect::<Vec<_>>(),
                    "public_urls": targets.iter().filter_map(|target| target.public_url.as_ref()).collect::<Vec<_>>(),
                }),
                NotificationEvent::StreamInactive {
                    days,
                    last_ended_at,
                } => serde_json::json!({
                    "event": "stream.inactive",
                    "message": message,
                    "timestamp": now,
                    "test": test,
                    "inactive_days": days,
                    "last_stream_ended_at": last_ended_at,
                }),
            },
        }
    }
}

#[derive(Debug, toasty::Model)]
#[table = "notification_deliveries"]
pub struct NotificationDelivery {
    #[key]
    #[auto]
    pub id: u64,
    pub rule_name: String,
    pub trigger: String,
    pub test: bool,
    pub finished_at_ms: u64,
    pub error: Option<String>,
}

#[derive(Clone)]
pub struct NotificationLog {
    database: toasty::Db,
    changed: watch::Sender<()>,
}

impl NotificationLog {
    pub(crate) fn new(database: toasty::Db) -> Self {
        Self {
            database,
            changed: watch::Sender::new(()),
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<()> {
        self.changed.subscribe()
    }

    pub async fn recent(&self) -> Result<Vec<NotificationDelivery>> {
        let mut database = self.database.clone();
        Ok(NotificationDelivery::all()
            .order_by(NotificationDelivery::fields().id().desc())
            .limit(DELIVERY_LOG_LIMIT)
            .exec(&mut database)
            .await?)
    }

    async fn deliver(
        &self,
        rule: &NotificationRule,
        client: &Client,
        event: &NotificationEvent,
        now: u64,
        test: bool,
    ) -> Result<()> {
        let url = rule
            .webhook_url
            .as_deref()
            .context("Save a webhook URL before testing this rule")?;
        let result = rule.send(url, client, event, now, test).await;
        let rule_name = rule.name.clone();
        let trigger = rule.trigger.label();
        let finished_at_ms = now_unix_ms();
        let error = result.as_ref().err().map(|error| format!("{error:#}"));
        let mut database = self.database.clone();
        let changed = self.changed.clone();
        // A stream transition can cancel pending requests while a completed delivery is being logged.
        let record = tokio::spawn(async move {
            match toasty::create!(NotificationDelivery {
                rule_name,
                trigger,
                test,
                finished_at_ms,
                error,
            })
            .exec(&mut database)
            .await
            {
                Ok(_) => changed.send_replace(()),
                Err(error) => tracing::warn!(%error, "Failed to record notification delivery"),
            }
        });
        if let Err(error) = record.await {
            tracing::warn!(%error, "Notification delivery log task failed");
        }
        result
    }
}

struct WatchTarget {
    name: String,
    public_url: Option<String>,
}

impl From<&TargetConfig> for WatchTarget {
    fn from(target: &TargetConfig) -> Self {
        Self {
            name: target.name.clone(),
            public_url: target.public_url.clone(),
        }
    }
}

impl WatchTarget {
    fn discord_link(&self) -> Option<String> {
        let url = reqwest::Url::parse(self.public_url.as_deref()?).ok()?;
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        let name = self
            .name
            .chars()
            .take(200)
            .collect::<String>()
            .replace('\\', "\\\\")
            .replace('[', "\\[")
            .replace(']', "\\]");
        let url = url.as_str().replace('(', "%28").replace(')', "%29");
        Some(format!("[{name}]({url})"))
    }
}

enum NotificationEvent {
    StreamStarted { targets: Vec<WatchTarget> },
    StreamInactive { days: u64, last_ended_at: u64 },
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
enum BroadcastHistory {
    #[default]
    NeverPublished,
    Publishing,
    Ended {
        at: u64,
        attempted_at: HashMap<String, u64>,
    },
}

impl BroadcastHistory {
    fn ended(at: u64) -> Self {
        Self::Ended {
            at,
            attempted_at: HashMap::new(),
        }
    }

    fn claim_inactivity(
        &mut self,
        rules: &[NotificationRule],
        now: u64,
    ) -> Option<(Vec<NotificationRule>, NotificationEvent)> {
        let Self::Ended { at, attempted_at } = self else {
            return None;
        };
        attempted_at.retain(|id, _| rules.iter().any(|rule| rule.id == *id));
        let days = now.saturating_sub(*at) / DAY_SECONDS;
        let mut due = Vec::new();
        for rule in active_rules(rules, NotificationTrigger::StreamInactive) {
            if days < u64::from(rule.inactive_days) {
                continue;
            }
            if let Some(previous) = attempted_at.get(&rule.id)
                && (!rule.repeat_daily || now.saturating_sub(*previous) < DAY_SECONDS)
            {
                continue;
            }
            attempted_at.insert(rule.id.clone(), now);
            due.push(rule.clone());
        }
        if due.is_empty() {
            return None;
        }
        Some((
            due,
            NotificationEvent::StreamInactive {
                days,
                last_ended_at: *at,
            },
        ))
    }
}

fn active_rules(
    rules: &[NotificationRule],
    trigger: NotificationTrigger,
) -> impl Iterator<Item = &NotificationRule> {
    rules
        .iter()
        .filter(move |rule| rule.enabled && rule.trigger == trigger && rule.webhook_url.is_some())
}

#[derive(Debug, toasty::Model)]
#[table = "notification_state"]
pub(crate) struct StoredNotificationState {
    #[key]
    pub(crate) id: i64,
    pub(crate) data: String,
}

pub(crate) struct Notifications {
    database: toasty::Db,
    log: NotificationLog,
    client: Client,
    history: BroadcastHistory,
    dirty: bool,
    pending: Option<tokio::task::JoinHandle<()>>,
}

impl Notifications {
    pub(crate) async fn load(
        mut database: toasty::Db,
        client: Client,
        log: NotificationLog,
    ) -> Result<Self> {
        let record =
            StoredNotificationState::filter(StoredNotificationState::fields().id().eq(1_i64))
                .first()
                .exec(&mut database)
                .await?;
        let mut history = match record {
            Some(record) => {
                serde_json::from_str(&record.data).context("Invalid notification state")?
            }
            None => BroadcastHistory::default(),
        };
        let dirty = matches!(history, BroadcastHistory::Publishing);
        if dirty {
            // The previous process exited while live. The end time is unknown.
            history = BroadcastHistory::ended(now_unix_secs());
        }
        let mut notifications = Self {
            database,
            log,
            client,
            history,
            dirty,
            pending: None,
        };
        notifications.flush_history().await;
        Ok(notifications)
    }

    pub(crate) async fn started(&mut self, rules: &[NotificationRule], targets: &[TargetConfig]) {
        if let Some(pending) = self.pending.take() {
            pending.abort();
        }
        let now = now_unix_secs();
        self.history = BroadcastHistory::Publishing;
        self.dirty = true;
        self.flush_history().await;
        let rules = active_rules(rules, NotificationTrigger::StreamStarted)
            .cloned()
            .collect();
        let targets = targets.iter().map(WatchTarget::from).collect();
        self.pending = self.dispatch(rules, NotificationEvent::StreamStarted { targets }, now);
    }

    pub(crate) async fn ended(&mut self) {
        self.history = BroadcastHistory::ended(now_unix_secs());
        self.dirty = true;
        self.flush_history().await;
    }

    pub(crate) async fn check_inactivity(&mut self, rules: &[NotificationRule]) {
        if !self.flush_history().await {
            return;
        }
        let now = now_unix_secs();
        let mut history = self.history.clone();
        if let Some((due, event)) = history.claim_inactivity(rules, now) {
            // Commit the attempt before sending. A restart won't replay a reminder
            // whose HTTP result was lost.
            match self.save(&history).await {
                Ok(()) => {
                    self.history = history;
                    self.pending = self.dispatch(due, event, now);
                }
                Err(error) => tracing::warn!(%error, "Failed to save notification attempts"),
            }
        }
    }

    async fn flush_history(&mut self) -> bool {
        if self.dirty {
            if let Err(error) = self.save(&self.history).await {
                tracing::warn!(%error, "Failed to save notification history");
                return false;
            }
            self.dirty = false;
        }
        true
    }

    async fn save(&self, history: &BroadcastHistory) -> Result<()> {
        let data = serde_json::to_string(history)?;
        let mut database = self.database.clone();
        if let Some(mut record) =
            StoredNotificationState::filter(StoredNotificationState::fields().id().eq(1_i64))
                .first()
                .exec(&mut database)
                .await?
        {
            record.update().data(data).exec(&mut database).await?;
        } else {
            toasty::create!(StoredNotificationState { id: 1, data })
                .exec(&mut database)
                .await?;
        }
        Ok(())
    }

    fn dispatch(
        &self,
        rules: Vec<NotificationRule>,
        event: NotificationEvent,
        now: u64,
    ) -> Option<tokio::task::JoinHandle<()>> {
        if rules.is_empty() {
            return None;
        }
        let client = self.client.clone();
        let log = self.log.clone();
        Some(tokio::spawn(async move {
            futures_util::future::join_all(rules.iter().map(|rule| async {
                if let Err(error) = log.deliver(rule, &client, &event, now, false).await {
                    tracing::warn!(rule_id = %rule.id, error = %format!("{error:#}"), "Notification delivery failed");
                }
            })).await;
        }))
    }
}

impl Drop for Notifications {
    fn drop(&mut self) {
        if let Some(pending) = self.pending.take() {
            pending.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reminder(repeat_daily: bool) -> NotificationRule {
        NotificationRule {
            trigger: NotificationTrigger::StreamInactive,
            inactive_days: 7,
            repeat_daily,
            enabled: true,
            webhook_url: Some("https://192.0.2.1/hook".into()),
            ..NotificationRule::new().unwrap()
        }
    }

    #[test]
    fn inactivity_counts_from_the_end_and_repeats_from_the_last_attempt() {
        let rules = [reminder(true), reminder(false)];
        let end = 100;
        let late = end + 10 * DAY_SECONDS;
        let mut history = BroadcastHistory::default();
        assert!(history.claim_inactivity(&rules, late).is_none());

        history = BroadcastHistory::ended(end);
        assert!(
            history
                .claim_inactivity(&rules, end + 7 * DAY_SECONDS - 1)
                .is_none()
        );
        let (due, event) = history.claim_inactivity(&rules, late).unwrap();
        assert_eq!(due, rules);
        assert!(matches!(
            event,
            NotificationEvent::StreamInactive {
                days: 10,
                last_ended_at: 100
            }
        ));
        assert!(
            history
                .claim_inactivity(&rules, late + DAY_SECONDS - 1)
                .is_none()
        );
        assert_eq!(
            history
                .claim_inactivity(&rules, late + DAY_SECONDS)
                .unwrap()
                .0,
            rules[..1]
        );

        history = BroadcastHistory::Publishing;
        assert!(
            history
                .claim_inactivity(&rules, late + 20 * DAY_SECONDS)
                .is_none()
        );
        history = BroadcastHistory::ended(late + DAY_SECONDS);
        assert_eq!(
            history
                .claim_inactivity(&rules, late + 8 * DAY_SECONDS)
                .unwrap()
                .0,
            rules
        );
    }

    #[tokio::test]
    async fn reminder_attempt_survives_reload() {
        let directory = std::env::temp_dir().join(format!(
            "rtmp-notifications-{}",
            NotificationRule::new().unwrap().id
        ));
        std::fs::create_dir(&directory).unwrap();
        let database = crate::db::connect(&directory.join("notifications.sqlite3"))
            .await
            .unwrap();
        crate::db::run_migrations(&database).await.unwrap();
        let client = Client::new();
        let log = NotificationLog::new(database.clone());
        let notifications = Notifications::load(database.clone(), client.clone(), log.clone())
            .await
            .unwrap();
        let mut history = BroadcastHistory::ended(0);
        let rules = [reminder(false)];
        assert!(history.claim_inactivity(&rules, 7 * DAY_SECONDS).is_some());
        notifications.save(&history).await.unwrap();
        drop(notifications);

        let mut reloaded = Notifications::load(database.clone(), client, log)
            .await
            .unwrap();
        assert!(
            reloaded
                .history
                .claim_inactivity(&rules, 14 * DAY_SECONDS)
                .is_none()
        );
        drop(reloaded);
        drop(database);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn event_payload_uses_public_watch_links_and_renders_reminders() {
        let mut rule = NotificationRule::new().unwrap();
        let target = TargetConfig {
            name: "Twitch".into(),
            url: "rtmps://192.0.2.1/app".into(),
            stream_key: "secret-stream-key".into(),
            public_url: Some("https://192.0.2.2/watch".into()),
            enabled: true,
        };
        let event = NotificationEvent::StreamStarted {
            targets: vec![WatchTarget::from(&target)],
        };
        for format in [NotificationFormat::Discord, NotificationFormat::Json] {
            rule.format = format;
            let payload = rule.payload(&event, 5, false).to_string();
            assert!(payload.contains("https://192.0.2.2/watch"));
            assert!(!payload.contains("192.0.2.1"));
            assert!(!payload.contains("secret-stream-key"));
        }

        rule.message = "No stream for {days} days".into();
        let event = NotificationEvent::StreamInactive {
            days: 8,
            last_ended_at: 5,
        };
        let payload = rule.payload(&event, 8 * DAY_SECONDS + 5, true);
        assert_eq!(payload["event"], "stream.inactive");
        assert_eq!(payload["message"], "No stream for 8 days");
        assert_eq!(payload["test"], true);
        assert_eq!(payload["last_stream_ended_at"], 5);
    }
}
