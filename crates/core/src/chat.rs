use crate::config::ChatSettings;
use crate::metrics::Metrics;
use crate::util::{non_empty, now_unix_ms};
use anyhow::{Context, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_valid::Validate;
use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use toasty::Executor;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;

pub mod automations;
pub mod kick;
pub mod twitch;
pub mod types;
pub mod util;
pub mod x;
pub mod youtube;
pub mod youtube_grpc;

pub use types::{
    ChatMessagePart, ChatState, EnqueueOutcome, IncomingChatMessage, PollOption, PollPhase,
    PollState, PomodoroState, Source, YouTubeChatConfig, YouTubeChatSink, YouTubeChatTarget,
    YouTubeIngestState, YouTubeIngestStatus, YouTubeOAuthConfig,
};

const INBOX_PREVIEW_LIMIT: usize = 10;
const SEEN_ID_RETENTION_MULTIPLIER: usize = 4;
const ACTOR_COMMAND_CAPACITY: usize = 64;
const OVERLAY_CHANGE_CHANNEL_CAPACITY: usize = 256;
const STATUS_DETAIL_LIMIT: usize = 240;
static NEXT_CHAT_HANDLE_ID: AtomicU64 = AtomicU64::new(1);
pub const POMODORO_MIN_DURATION_SECS: u64 = 60;
pub const POMODORO_MAX_DURATION_SECS: u64 = 45 * 60;
pub const POMODORO_DEFAULT_MESSAGE: &str = "Focus mode — chat paused";
pub const POMODORO_MAX_MESSAGE_CHARS: usize = 280;
pub const POLL_MIN_OPTIONS: usize = 2;
pub const POLL_MAX_OPTIONS: usize = 6;
pub const POLL_MAX_QUESTION_CHARS: usize = 280;
pub const POLL_MAX_OPTION_CHARS: usize = 120;
pub const POLL_MIN_RESULTS_SECS: u64 = 1;
pub const POLL_MAX_RESULTS_SECS: u64 = 300;

impl IncomingChatMessage {
    pub fn normalized(mut self) -> Result<Self> {
        self.external_id = self.external_id.trim().to_string();
        self.author = self.author.trim().to_string();
        self.text = self.text.trim().to_string();
        self.parts.retain(|part| match part {
            ChatMessagePart::Text(text) => !text.is_empty(),
            ChatMessagePart::Emoji { alt, url } => !alt.is_empty() && !url.is_empty(),
        });
        self.user_id = non_empty(self.user_id);
        self.avatar_url = non_empty(self.avatar_url);
        self.sent_at = non_empty(self.sent_at);

        self.validate()
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;

        Ok(self)
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct TestChatMessageRequest {
    #[serde(default)]
    pub source: Option<Source>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub avatar_url: Option<String>,
}

const SAMPLE_TEST_MESSAGES: &[(Source, &str, &str)] = &[
    (
        Source::Twitch,
        "Gabriel",
        "Look up from the relentless noise of your daily life and listen to the quiet intuition guiding you, because the answers you seek have already been spoken.",
    ),
    (
        Source::YouTube,
        "Michael",
        "Stand firm against the fear that seeks to paralyze this world, for you have the inherent strength and courage to protect what is right.",
    ),
    (
        Source::Kick,
        "Raphael",
        "Forgive yourself for the heavy burdens you were never meant to carry alone, and allow your exhausted mind and body the necessary grace to truly heal.",
    ),
    (
        Source::X,
        "Uriel",
        "Seek the light of truth in times of manufactured chaos, remembering that real wisdom is found in calm discernment rather than the loudest voices.",
    ),
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: u64,
    pub source: Source,
    pub external_id: String,
    pub author: String,
    pub text: String,
    pub parts: Vec<ChatMessagePart>,
    pub avatar_url: Option<String>,
    pub sent_at: Option<String>,
    pub received_at_unix_ms: u64,
}

#[derive(Debug, toasty::Model)]
#[table = "chat_messages"]
struct StoredChatMessage {
    #[key]
    #[auto]
    id: u64,
    source: String,
    external_id: String,
    author: String,
    text: String,
    emoji_data: Option<String>,
    avatar_url: Option<String>,
    sent_at: Option<String>,
    received_at_unix_ms: u64,
}

#[derive(Debug, toasty::Model)]
#[table = "chat_seen"]
#[unique(
    name = "index_chat_seen_by_source_and_external_id",
    source,
    external_id
)]
struct StoredChatSeen {
    #[key]
    #[auto]
    id: u64,
    source: String,
    external_id: String,
}

#[derive(Debug, toasty::Model)]
#[table = "chat_state"]
struct StoredChatState {
    #[key]
    id: u64,
    dropped: u64,
}

/// Durable focus-timer row so an active pomodoro survives process restarts.
/// Single-row table (`id = 1`); absent when no pomodoro is active.
#[derive(Debug, toasty::Model)]
#[table = "chat_pomodoro"]
struct StoredPomodoro {
    #[key]
    id: u64,
    message: String,
    started_at_unix_ms: u64,
    ends_at_unix_ms: u64,
}

#[derive(Debug, toasty::Model)]
#[table = "chat_poll"]
struct StoredPoll {
    #[key]
    id: u64,
    question: String,
    options_data: String,
    started_at_unix_ms: u64,
    stopped_at_unix_ms: Option<u64>,
    results_ends_at_unix_ms: Option<u64>,
}

#[derive(Debug, toasty::Model)]
#[table = "chat_poll_votes"]
#[unique(name = "index_chat_poll_votes_by_poll_and_voter", poll_id, voter_key)]
struct StoredPollVote {
    #[key]
    #[auto]
    id: u64,
    poll_id: u64,
    voter_key: String,
    option_number: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatInboxSnapshot {
    pub messages: Vec<ChatMessage>,
    pub queued: usize,
    pub dropped: u64,
    #[serde(default)]
    pub pomodoro: Option<PomodoroState>,
    #[serde(default)]
    pub poll: Option<PollState>,
    #[serde(default)]
    pub revision: u64,
}

#[derive(Debug, Clone)]
pub enum ChatOverlayChange {
    Append {
        revision: u64,
        message: ChatMessage,
        highlighted: bool,
    },
    Reset {
        revision: u64,
    },
}

impl ChatOverlayChange {
    pub fn revision(&self) -> u64 {
        match self {
            Self::Append { revision, .. } | Self::Reset { revision } => *revision,
        }
    }
}

struct EnqueueResult {
    outcome: EnqueueOutcome,
    inserted: Option<ChatMessage>,
    evicted: bool,
    queued_after: usize,
}

pub fn validate_pomodoro(message: &str, duration_secs: u64) -> Result<(String, u64)> {
    anyhow::ensure!(
        (POMODORO_MIN_DURATION_SECS..=POMODORO_MAX_DURATION_SECS).contains(&duration_secs),
        "Pomodoro duration must be between {} and {} minutes",
        POMODORO_MIN_DURATION_SECS / 60,
        POMODORO_MAX_DURATION_SECS / 60,
    );
    let trimmed = message.trim();
    let message = if trimmed.is_empty() {
        POMODORO_DEFAULT_MESSAGE.to_string()
    } else {
        trimmed.to_string()
    };
    anyhow::ensure!(
        message.chars().count() <= POMODORO_MAX_MESSAGE_CHARS,
        "Pomodoro message must be at most {POMODORO_MAX_MESSAGE_CHARS} characters",
    );
    Ok((message, duration_secs))
}

pub fn validate_poll(
    question: &str,
    options: &[String],
    results_secs: u64,
) -> Result<(String, Vec<String>, u64)> {
    anyhow::ensure!(
        (POLL_MIN_RESULTS_SECS..=POLL_MAX_RESULTS_SECS).contains(&results_secs),
        "Poll results duration must be between {POLL_MIN_RESULTS_SECS} and {POLL_MAX_RESULTS_SECS} seconds"
    );
    let question = question.trim().to_string();
    anyhow::ensure!(
        !question.is_empty() && question.chars().count() <= POLL_MAX_QUESTION_CHARS,
        "Poll question must be between 1 and {POLL_MAX_QUESTION_CHARS} characters"
    );
    let options = options
        .iter()
        .map(|option| option.trim().to_string())
        .filter(|option| !option.is_empty())
        .collect::<Vec<_>>();
    anyhow::ensure!(
        (POLL_MIN_OPTIONS..=POLL_MAX_OPTIONS).contains(&options.len()),
        "Polls must have between {POLL_MIN_OPTIONS} and {POLL_MAX_OPTIONS} options"
    );
    anyhow::ensure!(
        options
            .iter()
            .all(|option| option.chars().count() <= POLL_MAX_OPTION_CHARS),
        "Poll options must be at most {POLL_MAX_OPTION_CHARS} characters"
    );
    Ok((question, options, results_secs))
}

/// SQLite-backed persistent chat inbox with bounded queue capacity and deduplication.
pub struct ChatInbox {
    capacity: usize,
    seen_count: usize,
    queue_mode: bool,
    database: toasty::Db,
}

impl ChatInbox {
    fn seen_retention_capacity(&self) -> usize {
        self.capacity.saturating_mul(SEEN_ID_RETENTION_MULTIPLIER)
    }

    pub async fn open(path: &Path, capacity: usize) -> Result<Self> {
        anyhow::ensure!(capacity > 0, "chat queue capacity must be positive");
        // Full model registry: this file is shared with the config store
        // (see `crate::db::connect`).
        let database = crate::db::connect(path).await?;
        crate::db::run_migrations(&database).await?;
        Self::from_database(database, capacity).await
    }

    async fn from_database(database: toasty::Db, capacity: usize) -> Result<Self> {
        let mut database = database.clone();
        let state = StoredChatState::filter(StoredChatState::fields().id().eq(1_u64))
            .first()
            .exec(&mut database)
            .await
            .context("Failed to load chat state after migrations")?;
        if state.is_none() {
            toasty::create!(StoredChatState { id: 1, dropped: 0 })
                .exec(&mut database)
                .await?;
        }

        let mut inbox = Self {
            capacity,
            seen_count: 0,
            queue_mode: true,
            database,
        };
        inbox.trim_to_capacity().await?;
        Ok(inbox)
    }

    pub async fn enqueue(&mut self, incoming: IncomingChatMessage) -> Result<EnqueueOutcome> {
        Ok(self.enqueue_with_effect(incoming).await?.outcome)
    }

    async fn enqueue_with_effect(
        &mut self,
        incoming: IncomingChatMessage,
    ) -> Result<EnqueueResult> {
        let incoming = incoming.normalized()?;
        let mut database = self.database.clone();
        let mut transaction = database.transaction().await?;

        if !claim_message(&mut transaction, &incoming).await? {
            return Ok(EnqueueResult {
                outcome: EnqueueOutcome::Duplicate,
                inserted: None,
                evicted: false,
                queued_after: 0,
            });
        }
        let next_seen_count = trim_seen_after_claim(
            &mut transaction,
            self.seen_count,
            self.seen_retention_capacity(),
        )
        .await?;

        let message_count = count_messages(&mut transaction).await?;
        let mut evicted = false;
        if self.queue_mode && message_count >= self.capacity {
            increment_dropped(&mut transaction, 1).await?;
            if self.capacity == 1 {
                transaction.commit().await?;
                self.seen_count = next_seen_count;
                return Ok(EnqueueResult {
                    outcome: EnqueueOutcome::Dropped,
                    inserted: None,
                    evicted: false,
                    queued_after: message_count,
                });
            }
            let mut messages = ordered_messages(&mut transaction, 2).await?;
            remove_oldest_waiting(&mut messages, &mut transaction).await?;
            evicted = true;
        }

        let emoji_data = (!incoming.parts.is_empty())
            .then(|| serde_json::to_string(&incoming.parts))
            .transpose()?;
        let received_at_unix_ms = now_unix_ms();
        let created = toasty::create!(StoredChatMessage {
            source: incoming.source.to_string(),
            external_id: incoming.external_id.clone(),
            author: incoming.author.clone(),
            text: incoming.text.clone(),
            emoji_data,
            avatar_url: incoming.avatar_url.clone(),
            sent_at: incoming.sent_at.clone(),
            received_at_unix_ms,
        })
        .exec(&mut transaction)
        .await?;
        transaction.commit().await?;
        self.seen_count = next_seen_count;

        let parts = if incoming.parts.is_empty() {
            vec![ChatMessagePart::Text(incoming.text.clone())]
        } else {
            incoming.parts
        };
        let inserted = ChatMessage {
            id: created.id,
            source: incoming.source,
            external_id: incoming.external_id,
            author: incoming.author,
            text: incoming.text,
            parts,
            avatar_url: incoming.avatar_url,
            sent_at: incoming.sent_at,
            received_at_unix_ms,
        };
        let queued_after = if evicted {
            message_count
        } else {
            message_count.saturating_add(1)
        };
        Ok(EnqueueResult {
            outcome: EnqueueOutcome::Accepted,
            inserted: Some(inserted),
            evicted,
            queued_after,
        })
    }

    pub async fn acknowledge(&mut self, expected_id: u64) -> Result<bool> {
        let mut database = self.database.clone();
        let Some(message) = ordered_messages(&mut database, 1).await?.into_iter().next() else {
            return Ok(false);
        };
        if message.id != expected_id {
            return Ok(false);
        }
        message.delete().exec(&mut database).await?;
        Ok(true)
    }

    pub async fn clear_messages(&mut self) -> Result<()> {
        let mut database = self.database.clone();
        toasty::sql::statement("DELETE FROM \"chat_messages\"")
            .exec(&mut database)
            .await?;
        Ok(())
    }

    pub async fn snapshot(&self) -> Result<ChatInboxSnapshot> {
        let mut database = self.database.clone();
        let queued = count_messages(&mut database).await?;
        let message_limit = if self.queue_mode {
            INBOX_PREVIEW_LIMIT
        } else {
            queued
        };
        let messages = ordered_messages(&mut database, message_limit).await?;
        let messages = messages
            .iter()
            .map(chat_message_from_model)
            .collect::<Result<_>>()?;
        let dropped = load_state(&mut database).await?.dropped;

        Ok(ChatInboxSnapshot {
            messages,
            queued,
            dropped,
            pomodoro: None,
            poll: None,
            revision: 0,
        })
    }

    async fn counts_snapshot(&self) -> Result<ChatInboxSnapshot> {
        let mut database = self.database.clone();
        let queued = count_messages(&mut database).await?;
        let dropped = load_state(&mut database).await?.dropped;
        Ok(ChatInboxSnapshot {
            messages: Vec::new(),
            queued,
            dropped,
            pomodoro: None,
            poll: None,
            revision: 0,
        })
    }

    pub async fn resize(&mut self, capacity: usize) -> Result<()> {
        let _ = self.apply_queue_settings(self.queue_mode, capacity).await?;
        Ok(())
    }

    pub async fn set_queue_mode(&mut self, enabled: bool) -> Result<()> {
        let _ = self.apply_queue_settings(enabled, self.capacity).await?;
        Ok(())
    }

    async fn apply_queue_settings(&mut self, queue_mode: bool, capacity: usize) -> Result<bool> {
        anyhow::ensure!(capacity > 0, "chat queue capacity must be positive");
        let mode_changed = self.queue_mode != queue_mode;
        self.queue_mode = queue_mode;
        self.capacity = capacity;
        let trimmed = if self.queue_mode {
            self.trim_to_capacity().await?
        } else {
            let mut database = self.database.clone();
            let mut transaction = database.transaction().await?;
            let seen_count =
                trim_seen_to_capacity(&mut transaction, self.seen_retention_capacity()).await?;
            transaction.commit().await?;
            self.seen_count = seen_count;
            false
        };
        Ok(mode_changed || trimmed)
    }

    /// Loads the persisted pomodoro, deleting it if already expired.
    /// Used once at startup to rehydrate focus mode after a restart.
    pub async fn load_persisted_pomodoro(&self) -> Result<Option<PomodoroState>> {
        let mut database = self.database.clone();
        let Some(row) = StoredPomodoro::filter(StoredPomodoro::fields().id().eq(1_u64))
            .first()
            .exec(&mut database)
            .await?
        else {
            return Ok(None);
        };
        let pomodoro = PomodoroState {
            message: row.message.clone(),
            started_at_unix_ms: row.started_at_unix_ms,
            ends_at_unix_ms: row.ends_at_unix_ms,
        };
        if pomodoro.is_expired(now_unix_ms()) {
            row.delete().exec(&mut database).await?;
            return Ok(None);
        }
        Ok(Some(pomodoro))
    }

    pub async fn save_persisted_pomodoro(&self, pomodoro: &PomodoroState) -> Result<()> {
        let mut database = self.database.clone();
        if let Some(mut row) = StoredPomodoro::filter(StoredPomodoro::fields().id().eq(1_u64))
            .first()
            .exec(&mut database)
            .await?
        {
            row.update()
                .message(pomodoro.message.clone())
                .started_at_unix_ms(pomodoro.started_at_unix_ms)
                .ends_at_unix_ms(pomodoro.ends_at_unix_ms)
                .exec(&mut database)
                .await?;
        } else {
            toasty::create!(StoredPomodoro {
                id: 1,
                message: pomodoro.message.clone(),
                started_at_unix_ms: pomodoro.started_at_unix_ms,
                ends_at_unix_ms: pomodoro.ends_at_unix_ms,
            })
            .exec(&mut database)
            .await?;
        }
        Ok(())
    }

    pub async fn clear_persisted_pomodoro(&self) -> Result<()> {
        let mut database = self.database.clone();
        if let Some(row) = StoredPomodoro::filter(StoredPomodoro::fields().id().eq(1_u64))
            .first()
            .exec(&mut database)
            .await?
        {
            row.delete().exec(&mut database).await?;
        }
        Ok(())
    }

    pub async fn load_persisted_poll(&self) -> Result<Option<PollState>> {
        let mut database = self.database.clone();
        let Some(row) = StoredPoll::filter(StoredPoll::fields().id().eq(1_u64))
            .first()
            .exec(&mut database)
            .await?
        else {
            return Ok(None);
        };
        let phase = match (row.stopped_at_unix_ms, row.results_ends_at_unix_ms) {
            (Some(stopped_at_unix_ms), Some(results_ends_at_unix_ms)) => {
                PollPhase::ShowingResults {
                    stopped_at_unix_ms,
                    results_ends_at_unix_ms,
                }
            }
            _ => PollPhase::Active,
        };
        let poll = PollState {
            question: row.question.clone(),
            options: serde_json::from_str(&row.options_data)
                .context("Stored poll has invalid option data")?,
            started_at_unix_ms: row.started_at_unix_ms,
            phase,
        };
        if !poll.is_active() && !poll.is_showing_results(now_unix_ms()) {
            self.clear_persisted_poll().await?;
            return Ok(None);
        }
        Ok(Some(poll))
    }

    pub async fn save_persisted_poll(&self, poll: &PollState) -> Result<()> {
        let mut database = self.database.clone();
        let options_data = serde_json::to_string(&poll.options)?;
        if let Some(mut row) = StoredPoll::filter(StoredPoll::fields().id().eq(1_u64))
            .first()
            .exec(&mut database)
            .await?
        {
            row.update()
                .question(poll.question.clone())
                .options_data(options_data)
                .started_at_unix_ms(poll.started_at_unix_ms)
                .stopped_at_unix_ms(poll.stopped_at_unix_ms())
                .results_ends_at_unix_ms(poll.results_ends_at_unix_ms())
                .exec(&mut database)
                .await?;
        } else {
            toasty::create!(StoredPoll {
                id: 1,
                question: poll.question.clone(),
                options_data,
                started_at_unix_ms: poll.started_at_unix_ms,
                stopped_at_unix_ms: poll.stopped_at_unix_ms(),
                results_ends_at_unix_ms: poll.results_ends_at_unix_ms(),
            })
            .exec(&mut database)
            .await?;
        }
        Ok(())
    }

    pub async fn clear_poll_votes(&self) -> Result<()> {
        let mut database = self.database.clone();
        toasty::sql::statement("DELETE FROM chat_poll_votes WHERE poll_id = 1")
            .exec(&mut database)
            .await?;
        Ok(())
    }

    pub async fn clear_persisted_poll(&self) -> Result<()> {
        self.clear_poll_votes().await?;
        let mut database = self.database.clone();
        if let Some(row) = StoredPoll::filter(StoredPoll::fields().id().eq(1_u64))
            .first()
            .exec(&mut database)
            .await?
        {
            row.delete().exec(&mut database).await?;
        }
        Ok(())
    }

    async fn record_poll_vote(
        &mut self,
        incoming: &IncomingChatMessage,
        option_number: u8,
    ) -> Result<PollVoteOutcome> {
        let mut database = self.database.clone();
        let mut transaction = database.transaction().await?;
        if !claim_message(&mut transaction, incoming).await? {
            return Ok(PollVoteOutcome::Duplicate);
        }
        let next_seen_count = trim_seen_after_claim(
            &mut transaction,
            self.seen_count,
            self.seen_retention_capacity(),
        )
        .await?;

        let voter_key = poll_voter_key(incoming);
        let previous_option = StoredPollVote::filter(
            StoredPollVote::fields()
                .poll_id()
                .eq(1_u64)
                .and(StoredPollVote::fields().voter_key().eq(&voter_key)),
        )
        .first()
        .exec(&mut transaction)
        .await?;
        let previous_option = if let Some(mut vote) = previous_option {
            let previous = u8::try_from(vote.option_number)
                .context("Stored poll vote has an invalid option number")?;
            vote.update()
                .option_number(u64::from(option_number))
                .exec(&mut transaction)
                .await?;
            Some(previous)
        } else {
            toasty::create!(StoredPollVote {
                poll_id: 1,
                voter_key,
                option_number: u64::from(option_number),
            })
            .exec(&mut transaction)
            .await?;
            None
        };
        transaction.commit().await?;
        self.seen_count = next_seen_count;
        Ok(PollVoteOutcome::Accepted { previous_option })
    }

    async fn trim_to_capacity(&mut self) -> Result<bool> {
        let mut database = self.database.clone();
        let mut transaction = database.transaction().await?;
        let message_count = count_messages(&mut transaction).await?;
        let excess = message_count.saturating_sub(self.capacity);
        delete_oldest_waiting_messages(&mut transaction, excess).await?;
        if excess > 0 {
            increment_dropped(&mut transaction, excess).await?;
        }
        let seen_count =
            trim_seen_to_capacity(&mut transaction, self.seen_retention_capacity()).await?;
        transaction.commit().await?;
        self.seen_count = seen_count;
        Ok(excess > 0)
    }
}

fn chat_message_from_model(message: &StoredChatMessage) -> Result<ChatMessage> {
    let parts = message
        .emoji_data
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .with_context(|| format!("Stored chat message {} has invalid emoji data", message.id))?
        .unwrap_or_else(|| vec![ChatMessagePart::Text(message.text.clone())]);
    Ok(ChatMessage {
        id: message.id,
        source: message
            .source
            .parse()
            .with_context(|| format!("Stored chat message {} has an invalid source", message.id))?,
        external_id: message.external_id.clone(),
        author: message.author.clone(),
        text: message.text.clone(),
        parts,
        avatar_url: message.avatar_url.clone(),
        sent_at: message.sent_at.clone(),
        received_at_unix_ms: message.received_at_unix_ms,
    })
}

fn poll_voter_key(message: &IncomingChatMessage) -> String {
    format!(
        "{}:{}",
        message.source,
        message.author.trim().to_ascii_lowercase()
    )
}

fn parse_poll_vote(text: &str, option_count: usize) -> Option<u8> {
    let number = text.trim().parse::<usize>().ok()?;
    (1..=option_count)
        .contains(&number)
        .then(|| u8::try_from(number).ok())
        .flatten()
}

enum PollVoteOutcome {
    Accepted { previous_option: Option<u8> },
    Duplicate,
}

/// The first message is currently on-air. Eviction therefore starts at the
/// oldest waiting message and never removes the on-air item.
async fn remove_oldest_waiting(
    messages: &mut Vec<StoredChatMessage>,
    executor: &mut dyn Executor,
) -> Result<()> {
    anyhow::ensure!(messages.len() > 1, "Cannot evict a waiting chat message");
    messages.remove(1).delete().exec(executor).await?;
    Ok(())
}

async fn ordered_messages(
    executor: &mut dyn Executor,
    limit: usize,
) -> Result<Vec<StoredChatMessage>> {
    Ok(StoredChatMessage::all()
        .order_by(StoredChatMessage::fields().id().asc())
        .limit(limit)
        .exec(executor)
        .await?)
}

async fn count_messages(executor: &mut dyn Executor) -> Result<usize> {
    let count = StoredChatMessage::all().count().exec(executor).await?;
    usize::try_from(count).context("Chat message count exceeds platform limits")
}

async fn delete_oldest_waiting_messages(executor: &mut dyn Executor, amount: usize) -> Result<()> {
    if amount == 0 {
        return Ok(());
    }

    let current = ordered_messages(executor, 1)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("Cannot evict from an empty chat inbox"))?;
    let boundary = StoredChatMessage::all()
        .order_by(StoredChatMessage::fields().id().asc())
        .limit(1)
        .offset(amount + 1)
        .exec(executor)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("Chat inbox eviction boundary is missing"))?;

    toasty::sql::statement("DELETE FROM chat_messages WHERE id > ?1 AND id < ?2")
        .bind(current.id)
        .bind(boundary.id)
        .exec(executor)
        .await?;
    Ok(())
}

async fn increment_dropped(executor: &mut dyn Executor, amount: usize) -> Result<()> {
    let mut state = load_state(executor).await?;
    let dropped = state.dropped.saturating_add(amount as u64);
    state.update().dropped(dropped).exec(executor).await?;
    Ok(())
}

/// Claim a platform message in the same transaction as its effects.
async fn claim_message(
    executor: &mut dyn Executor,
    incoming: &IncomingChatMessage,
) -> Result<bool> {
    if message_seen(executor, incoming).await? {
        return Ok(false);
    }
    toasty::create!(StoredChatSeen {
        source: incoming.source.to_string(),
        external_id: incoming.external_id.clone()
    })
    .exec(executor)
    .await?;
    Ok(true)
}

async fn message_seen(executor: &mut dyn Executor, incoming: &IncomingChatMessage) -> Result<bool> {
    let seen = StoredChatSeen::filter(
        StoredChatSeen::fields()
            .source()
            .eq(incoming.source.as_str())
            .and(
                StoredChatSeen::fields()
                    .external_id()
                    .eq(&incoming.external_id),
            ),
    )
    .first()
    .exec(executor)
    .await?;
    Ok(seen.is_some())
}

async fn count_seen(executor: &mut dyn Executor) -> Result<usize> {
    let count = StoredChatSeen::all().count().exec(executor).await?;
    usize::try_from(count).context("Chat seen count exceeds platform limits")
}

/// Steady-state maintenance after a single new row has been inserted into `chat_seen`.
/// Avoids scanning the table on every claim by deleting only the single oldest row
/// via the primary key index when at capacity.
async fn trim_seen_after_claim(
    executor: &mut dyn Executor,
    previous_count: usize,
    retention_capacity: usize,
) -> Result<usize> {
    let after_insert = previous_count.saturating_add(1);
    if after_insert <= retention_capacity {
        return Ok(after_insert);
    }
    if after_insert == retention_capacity.saturating_add(1) && retention_capacity > 0 {
        toasty::sql::statement("DELETE FROM chat_seen WHERE id = (SELECT MIN(id) FROM chat_seen)")
            .exec(executor)
            .await?;
        return Ok(retention_capacity);
    }
    trim_seen_to_capacity(executor, retention_capacity).await
}

/// Reconciles `chat_seen` to at most `retention_capacity` newest rows on open or resize,
/// using actual row ordering so gaps in primary-key IDs are preserved accurately.
async fn trim_seen_to_capacity(
    executor: &mut dyn Executor,
    retention_capacity: usize,
) -> Result<usize> {
    let total = count_seen(executor).await?;
    if total <= retention_capacity {
        return Ok(total);
    }
    if retention_capacity == 0 {
        toasty::sql::statement("DELETE FROM chat_seen")
            .exec(executor)
            .await?;
        return Ok(0);
    }

    let excess = total - retention_capacity;
    if excess == 1 {
        toasty::sql::statement("DELETE FROM chat_seen WHERE id = (SELECT MIN(id) FROM chat_seen)")
            .exec(executor)
            .await?;
        return Ok(retention_capacity);
    }

    let boundary = if excess <= retention_capacity {
        StoredChatSeen::all()
            .order_by(StoredChatSeen::fields().id().asc())
            .limit(1)
            .offset(excess - 1)
            .exec(executor)
            .await?
            .into_iter()
            .next()
    } else {
        StoredChatSeen::all()
            .order_by(StoredChatSeen::fields().id().desc())
            .limit(1)
            .offset(retention_capacity)
            .exec(executor)
            .await?
            .into_iter()
            .next()
    };

    if let Some(boundary) = boundary {
        toasty::sql::statement("DELETE FROM chat_seen WHERE id <= ?1")
            .bind(boundary.id)
            .exec(executor)
            .await?;
    }
    Ok(retention_capacity)
}

async fn load_state(executor: &mut dyn Executor) -> Result<StoredChatState> {
    StoredChatState::filter(StoredChatState::fields().id().eq(1_u64))
        .first()
        .exec(executor)
        .await?
        .ok_or_else(|| anyhow::anyhow!("chat state row is missing"))
}

enum ChatCommand {
    SaveAutomation {
        id: Option<u64>,
        definition: automations::AutomationDefinition,
        respond_to: oneshot::Sender<Result<()>>,
    },
    ToggleAutomation {
        id: u64,
        enabled: bool,
        respond_to: oneshot::Sender<Result<()>>,
    },
    DeleteAutomation {
        id: u64,
        respond_to: oneshot::Sender<Result<()>>,
    },
    AutomationSnapshot {
        respond_to: oneshot::Sender<Result<automations::AutomationSnapshot>>,
    },
    AutomationMemory {
        respond_to: oneshot::Sender<Result<Vec<automations::AutomationMemoryGroup>>>,
    },
    NotifyChanged {
        respond_to: oneshot::Sender<Result<()>>,
    },
    ProcessWebhook {
        webhook: automations::IncomingWebhook,
        respond_to: oneshot::Sender<Result<bool>>,
    },
    ProcessInternalEvent {
        event: automations::InternalEvent,
        respond_to: oneshot::Sender<Result<bool>>,
    },
    Enqueue {
        message: IncomingChatMessage,
        respond_to: oneshot::Sender<Result<EnqueueOutcome>>,
    },
    Acknowledge {
        expected_id: u64,
        respond_to: oneshot::Sender<Result<bool>>,
    },
    ClearMessages {
        respond_to: oneshot::Sender<Result<()>>,
    },
    Snapshot {
        respond_to: oneshot::Sender<Result<ChatInboxSnapshot>>,
    },
    OverlaySnapshot {
        respond_to: oneshot::Sender<Result<ChatInboxSnapshot>>,
    },
    ApplyConfig {
        config: ChatSettings,
        respond_to: oneshot::Sender<Result<()>>,
    },
    SetYouTubePolling {
        config: ChatSettings,
        respond_to: oneshot::Sender<Result<()>>,
    },
    UpdateYouTubeStatus {
        state: YouTubeIngestState,
        detail: String,
        last_success_at_unix_ms: Option<u64>,
        newly_received: Option<u64>,
    },
    StartPomodoro {
        message: String,
        duration_secs: u64,
        respond_to: oneshot::Sender<Result<ChatInboxSnapshot>>,
    },
    StopPomodoro {
        respond_to: oneshot::Sender<Result<ChatInboxSnapshot>>,
    },
    ExpirePomodoro,
    StartPoll {
        question: String,
        options: Vec<String>,
        results_secs: u64,
        respond_to: oneshot::Sender<Result<ChatInboxSnapshot>>,
    },
    StopPoll {
        respond_to: oneshot::Sender<Result<ChatInboxSnapshot>>,
    },
    ClearPoll {
        respond_to: oneshot::Sender<Result<ChatInboxSnapshot>>,
    },
    ExpirePollResults,
}

pub type SpamKey = (Source, String, String);

/// Tracks recently accepted chat messages within a configurable time window
/// to suppress duplicate spam without scanning all active entries on each arrival.
///
/// Expects non-decreasing `Instant` timestamps (monotonic clock).
#[derive(Debug, Clone)]
pub struct SpamWindow {
    active: HashSet<Arc<SpamKey>>,
    expiry_order: VecDeque<(Instant, Arc<SpamKey>)>,
    window: Duration,
}

impl SpamWindow {
    pub fn new(window: Duration) -> Self {
        Self {
            active: HashSet::new(),
            expiry_order: VecDeque::new(),
            window,
        }
    }

    pub fn window(&self) -> Duration {
        self.window
    }

    pub fn set_window(&mut self, window: Duration) {
        self.window = window;
    }

    pub fn len(&self) -> usize {
        self.active.len()
    }

    pub fn is_empty(&self) -> bool {
        self.active.is_empty()
    }

    pub fn key_for(message: &IncomingChatMessage) -> SpamKey {
        let identity = message
            .user_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
            .map(|id| format!("id:{id}"))
            .unwrap_or_else(|| format!("name:{}", message.author.trim().to_lowercase()));
        (message.source, identity, message.text.trim().to_lowercase())
    }

    /// Expires entries outside the configured window as of `now`, returning the
    /// number of entries examined.
    pub fn expire(&mut self, now: Instant) -> usize {
        if let Some((newest_seen, _)) = self.expiry_order.back()
            && now.saturating_duration_since(*newest_seen) >= self.window
        {
            let expired = self.expiry_order.len();
            self.expiry_order.clear();
            self.active.clear();
            return expired;
        }

        let mut examined = 0;
        while let Some((seen, _)) = self.expiry_order.front() {
            examined += 1;
            if now.saturating_duration_since(*seen) < self.window {
                break;
            }
            if let Some((_, key)) = self.expiry_order.pop_front() {
                self.active.remove(&key);
            }
        }
        examined
    }

    /// Expires stale entries as of `now` and returns whether `key` is currently
    /// active in the spam window.
    pub fn check_duplicate(&mut self, key: &SpamKey, now: Instant) -> bool {
        self.expire(now);
        self.active.contains(key)
    }

    /// Records `key` as accepted at `now` without refreshing an already-active entry.
    pub fn record(&mut self, key: SpamKey, now: Instant) {
        if self.active.contains(&key) {
            return;
        }
        let key = Arc::new(key);
        self.active.insert(Arc::clone(&key));
        self.expiry_order.push_back((now, key));
    }

    /// Checks whether `key` is a duplicate as of `now`, recording it if fresh.
    /// Returns `(admitted, keys_examined)`.
    pub fn admit(&mut self, key: SpamKey, now: Instant) -> (bool, usize) {
        let examined = self.expire(now);
        if self.active.contains(&key) {
            return (false, examined);
        }
        let key = Arc::new(key);
        self.active.insert(Arc::clone(&key));
        self.expiry_order.push_back((now, key));
        (true, examined)
    }
}

/// Tracks a one-shot expiry timer (for Pomodoro focus mode or poll results)
/// so re-arming automatically aborts any previous timer and stale expiry
/// messages cannot clear a newly started item.
enum ExpiryTimer {
    Idle,
    Armed {
        ends_at_unix_ms: u64,
        handle: JoinHandle<()>,
    },
}

impl ExpiryTimer {
    fn arm(&mut self, ends_at_unix_ms: u64, handle: JoinHandle<()>) {
        self.cancel();
        *self = Self::Armed {
            ends_at_unix_ms,
            handle,
        };
    }

    fn cancel(&mut self) {
        if let Self::Armed { handle, .. } = std::mem::replace(self, Self::Idle) {
            handle.abort();
        }
    }

    fn is_due(&self, now_unix_ms: u64) -> bool {
        matches!(
            self,
            Self::Armed {
                ends_at_unix_ms,
                ..
            } if now_unix_ms >= *ends_at_unix_ms
        )
    }
}

/// Actor owning chat queue storage and background platform workers exclusively without mutexes.
struct ChatActor {
    inbox: ChatInbox,
    spam_window: SpamWindow,
    automation: automations::AutomationEngine,
    twitch_task: Option<JoinHandle<()>>,
    youtube_task: Option<JoinHandle<()>>,
    pomodoro_timer: ExpiryTimer,
    poll_timer: ExpiryTimer,
    poll_results_secs: u64,
    state: ChatState,
    state_tx: watch::Sender<ChatState>,
    memory_revision: u64,
    memory_revision_tx: watch::Sender<u64>,
    overlay_tx: broadcast::Sender<ChatOverlayChange>,
    http_client: Client,
    stream_status: watch::Receiver<crate::server::preview::StreamStatus>,
    config_rx: watch::Receiver<Arc<crate::config::AppConfig>>,
    oauth: crate::oauth::OAuthManager,
}

impl ChatActor {
    async fn run(mut self, mut receiver: mpsc::Receiver<ChatCommand>, handle: ChatHandle) {
        while let Some(command) = receiver.recv().await {
            match command {
                ChatCommand::SaveAutomation {
                    id,
                    definition,
                    respond_to,
                } => {
                    let result =
                        automations::save_with_memory_change(&self.inbox.database, id, definition)
                            .await;
                    let response = match result {
                        Ok(memory_changed) => {
                            self.notify_changed();
                            if memory_changed {
                                self.notify_memory_changed();
                            }
                            Ok(())
                        }
                        Err(error) => Err(error),
                    };
                    let _ = respond_to.send(response);
                }
                ChatCommand::ToggleAutomation {
                    id,
                    enabled,
                    respond_to,
                } => {
                    let result = automations::set_enabled(&self.inbox.database, id, enabled).await;
                    if result.is_ok() {
                        self.notify_changed();
                    }
                    let _ = respond_to.send(result);
                }
                ChatCommand::DeleteAutomation { id, respond_to } => {
                    let result =
                        automations::delete_with_memory_change(&self.inbox.database, id).await;
                    let response = match result {
                        Ok(memory_changed) => {
                            self.notify_changed();
                            if memory_changed {
                                self.notify_memory_changed();
                            }
                            Ok(())
                        }
                        Err(error) => Err(error),
                    };
                    let _ = respond_to.send(response);
                }
                ChatCommand::AutomationSnapshot { respond_to } => {
                    let _ = respond_to.send(automations::snapshot(&self.inbox.database).await);
                }
                ChatCommand::AutomationMemory { respond_to } => {
                    let _ =
                        respond_to.send(automations::memory_snapshot(&self.inbox.database).await);
                }
                ChatCommand::NotifyChanged { respond_to } => {
                    self.notify_changed();
                    self.notify_memory_changed();
                    let _ = respond_to.send(Ok(()));
                }
                ChatCommand::ProcessWebhook {
                    webhook,
                    respond_to,
                } => {
                    let result = match self.automation.process_webhook(&webhook).await {
                        Ok(Some(outcome)) => {
                            handle.metrics.add_automations_executed(outcome.succeeded);
                            handle.metrics.add_automations_failed(outcome.failed);
                            if outcome.executed {
                                self.notify_changed();
                            }
                            if outcome.memory_changed {
                                self.notify_memory_changed();
                            }
                            Ok(true)
                        }
                        Ok(None) => Ok(false),
                        Err(error) => Err(error),
                    };
                    let _ = respond_to.send(result);
                }
                ChatCommand::ProcessInternalEvent { event, respond_to } => {
                    let result = match self.automation.process_internal_event(&event).await {
                        Ok(Some(outcome)) => {
                            handle.metrics.add_automations_executed(outcome.succeeded);
                            handle.metrics.add_automations_failed(outcome.failed);
                            if outcome.executed {
                                self.notify_changed();
                            }
                            if outcome.memory_changed {
                                self.notify_memory_changed();
                            }
                            Ok(true)
                        }
                        Ok(None) => Ok(false),
                        Err(error) => Err(error),
                    };
                    let _ = respond_to.send(result);
                }
                ChatCommand::Enqueue {
                    message,
                    respond_to,
                } => {
                    let outcome = self.handle_enqueue(message, &handle.metrics).await;
                    if let Ok(outcome) = &outcome
                        && matches!(outcome, EnqueueOutcome::Accepted | EnqueueOutcome::Dropped)
                    {
                        handle.metrics.add_chat_messages_received(1);
                    }
                    let _ = respond_to.send(outcome);
                }
                ChatCommand::Acknowledge {
                    expected_id,
                    respond_to,
                } => {
                    let acknowledged = self.inbox.acknowledge(expected_id).await;
                    if let Ok(true) = acknowledged {
                        self.notify_overlay_reset();
                    }
                    let _ = respond_to.send(acknowledged);
                }
                ChatCommand::ClearMessages { respond_to } => {
                    let result = self.inbox.clear_messages().await;
                    if result.is_ok() {
                        self.notify_overlay_reset();
                    }
                    let _ = respond_to.send(result);
                }
                ChatCommand::Snapshot { respond_to } => {
                    let response = self.snapshot_with_overlay().await;
                    let _ = respond_to.send(response);
                }
                ChatCommand::OverlaySnapshot { respond_to } => {
                    let response = self.overlay_snapshot().await;
                    let _ = respond_to.send(response);
                }
                ChatCommand::ApplyConfig { config, respond_to } => {
                    let res = self.handle_apply_config(&config, &handle).await;
                    let _ = respond_to.send(res);
                }
                ChatCommand::SetYouTubePolling { config, respond_to } => {
                    self.configure_youtube(&config, &handle).await;
                    let _ = respond_to.send(Ok(()));
                }
                ChatCommand::UpdateYouTubeStatus {
                    state,
                    detail,
                    last_success_at_unix_ms,
                    newly_received,
                } => {
                    if self.youtube_task.is_none() {
                        continue;
                    }
                    let status = self
                        .state
                        .youtube_status
                        .get_or_insert_with(YouTubeIngestStatus::default);
                    status.state = state;
                    status.detail = detail.chars().take(STATUS_DETAIL_LIMIT).collect();
                    if let Some(last_success_at_unix_ms) = last_success_at_unix_ms {
                        status.last_success_at_unix_ms = Some(last_success_at_unix_ms);
                    }
                    if let Some(newly_received) = newly_received {
                        status.messages_received =
                            status.messages_received.saturating_add(newly_received);
                    }
                    self.state_tx.send_replace(self.state.clone());
                }
                ChatCommand::StartPomodoro {
                    message,
                    duration_secs,
                    respond_to,
                } => {
                    let response = self.start_pomodoro(&handle, message, duration_secs).await;
                    let _ = respond_to.send(response);
                }
                ChatCommand::StopPomodoro { respond_to } => {
                    let response = self.stop_pomodoro().await;
                    let _ = respond_to.send(response);
                }
                ChatCommand::ExpirePomodoro => {
                    if self.pomodoro_timer.is_due(now_unix_ms())
                        && let Err(error) = self.clear_pomodoro().await
                    {
                        tracing::warn!("Failed to clear expired pomodoro: {error:#}");
                    }
                }
                ChatCommand::StartPoll {
                    question,
                    options,
                    results_secs,
                    respond_to,
                } => {
                    let response = self.start_poll(question, options, results_secs).await;
                    let _ = respond_to.send(response);
                }
                ChatCommand::StopPoll { respond_to } => {
                    let response = self.stop_poll(&handle).await;
                    let _ = respond_to.send(response);
                }
                ChatCommand::ClearPoll { respond_to } => {
                    let response = self.clear_poll_and_snapshot().await;
                    let _ = respond_to.send(response);
                }
                ChatCommand::ExpirePollResults => {
                    if self.poll_timer.is_due(now_unix_ms())
                        && self
                            .state
                            .poll
                            .as_ref()
                            .is_some_and(|poll| !poll.is_active())
                        && let Err(error) = self.clear_poll().await
                    {
                        tracing::warn!("Failed to clear expired poll results: {error:#}");
                    }
                }
            }
        }
    }

    fn notify_changed(&mut self) {
        self.state.revision = self.state.revision.wrapping_add(1);
        self.state_tx.send_replace(self.state.clone());
    }

    fn notify_memory_changed(&mut self) {
        self.memory_revision = self.memory_revision.wrapping_add(1);
        self.memory_revision_tx.send_replace(self.memory_revision);
    }

    fn notify_overlay_append(&mut self, message: ChatMessage, highlighted: bool) {
        self.state.revision = self.state.revision.wrapping_add(1);
        self.state.overlay_revision = self.state.overlay_revision.wrapping_add(1);
        let revision = self.state.overlay_revision;
        self.state_tx.send_replace(self.state.clone());
        let _ = self.overlay_tx.send(ChatOverlayChange::Append {
            revision,
            message,
            highlighted,
        });
    }

    fn notify_overlay_reset(&mut self) {
        self.state.revision = self.state.revision.wrapping_add(1);
        self.state.overlay_revision = self.state.overlay_revision.wrapping_add(1);
        let revision = self.state.overlay_revision;
        self.state_tx.send_replace(self.state.clone());
        let _ = self.overlay_tx.send(ChatOverlayChange::Reset { revision });
    }

    fn active_pomodoro(&self) -> Option<PomodoroState> {
        let pomodoro = self.state.pomodoro.clone()?;
        if pomodoro.is_expired(now_unix_ms()) {
            None
        } else {
            Some(pomodoro)
        }
    }

    fn active_poll(&self) -> Option<PollState> {
        let poll = self.state.poll.clone()?;
        if poll.is_active() || poll.is_showing_results(now_unix_ms()) {
            Some(poll)
        } else {
            None
        }
    }

    async fn handle_enqueue(
        &mut self,
        message: IncomingChatMessage,
        metrics: &Metrics,
    ) -> Result<EnqueueOutcome> {
        let message = message.normalized()?;
        if message_seen(&mut self.inbox.database.clone(), &message).await? {
            return Ok(EnqueueOutcome::Duplicate);
        }
        let now = Instant::now();
        let key = SpamWindow::key_for(&message);
        if self.spam_window.check_duplicate(&key, now) {
            return Ok(EnqueueOutcome::Duplicate);
        }
        let outcome = self.handle_new_message(message, metrics).await?;
        if outcome != EnqueueOutcome::Duplicate {
            self.spam_window.record(key, now);
        }
        Ok(outcome)
    }

    async fn handle_new_message(
        &mut self,
        message: IncomingChatMessage,
        metrics: &Metrics,
    ) -> Result<EnqueueOutcome> {
        {
            let Some(outcome) = self.automation.process_message(&message).await? else {
                return Ok(EnqueueOutcome::Duplicate);
            };
            metrics.add_automations_executed(outcome.succeeded);
            metrics.add_automations_failed(outcome.failed);
            if outcome.executed {
                self.notify_changed();
            }
            if outcome.memory_changed {
                self.notify_memory_changed();
            }
            if outcome.consumed {
                return Ok(EnqueueOutcome::Accepted);
            }
        }
        if let Some(poll) = self.state.poll.as_ref().filter(|poll| poll.is_active())
            && let Some(option_number) = parse_poll_vote(&message.text, poll.options.len())
        {
            let outcome = self.inbox.record_poll_vote(&message, option_number).await?;
            if let PollVoteOutcome::Accepted { previous_option } = outcome {
                let Some(poll) = self.state.poll.as_mut() else {
                    tracing::warn!("Active poll disappeared while recording vote");
                    return Ok(EnqueueOutcome::Accepted);
                };
                if let Some(previous_option) = previous_option
                    && let Some(previous) = poll
                        .options
                        .iter_mut()
                        .find(|o| o.number == previous_option)
                {
                    previous.votes = previous.votes.saturating_sub(1);
                }
                if let Some(current) = poll.options.iter_mut().find(|o| o.number == option_number) {
                    current.votes = current.votes.saturating_add(1);
                }
                self.inbox.save_persisted_poll(poll).await?;
                self.notify_overlay_reset();
                return Ok(EnqueueOutcome::Accepted);
            }
            return Ok(EnqueueOutcome::Duplicate);
        }
        let result = self.inbox.enqueue_with_effect(message).await?;
        match result.outcome {
            EnqueueOutcome::Accepted => {
                if self.state.pomodoro.is_some() || self.state.poll.is_some() || result.evicted {
                    self.notify_overlay_reset();
                } else if !self.inbox.queue_mode || result.queued_after <= INBOX_PREVIEW_LIMIT {
                    if let Some(inserted) = result.inserted {
                        self.notify_overlay_append(inserted, result.queued_after == 1);
                    } else {
                        self.notify_overlay_reset();
                    }
                } else {
                    self.notify_changed();
                }
            }
            EnqueueOutcome::Dropped => {
                self.notify_changed();
            }
            EnqueueOutcome::Duplicate => {}
        }
        Ok(result.outcome)
    }

    async fn clear_pomodoro(&mut self) -> Result<()> {
        self.pomodoro_timer.cancel();
        self.inbox.clear_persisted_pomodoro().await?;
        if self.state.pomodoro.take().is_some() {
            self.notify_overlay_reset();
        }
        Ok(())
    }

    async fn clear_poll(&mut self) -> Result<()> {
        self.poll_timer.cancel();
        self.inbox.clear_persisted_poll().await?;
        if self.state.poll.take().is_some() {
            self.notify_overlay_reset();
        }
        Ok(())
    }

    async fn clear_poll_and_snapshot(&mut self) -> Result<ChatInboxSnapshot> {
        self.clear_poll().await?;
        self.snapshot_with_overlay().await
    }

    async fn snapshot_with_overlay(&self) -> Result<ChatInboxSnapshot> {
        let mut snapshot = self.inbox.snapshot().await?;
        snapshot.pomodoro = self.active_pomodoro();
        snapshot.poll = self.active_poll();
        snapshot.revision = self.state.overlay_revision;
        Ok(snapshot)
    }

    async fn overlay_snapshot(&self) -> Result<ChatInboxSnapshot> {
        let pomodoro = self.active_pomodoro();
        let poll = self.active_poll();
        let mut snapshot = if pomodoro.is_some() || poll.is_some() {
            self.inbox.counts_snapshot().await?
        } else {
            self.inbox.snapshot().await?
        };
        snapshot.pomodoro = pomodoro;
        snapshot.poll = poll;
        snapshot.revision = self.state.overlay_revision;
        Ok(snapshot)
    }

    async fn start_pomodoro(
        &mut self,
        handle: &ChatHandle,
        message: String,
        duration_secs: u64,
    ) -> Result<ChatInboxSnapshot> {
        let (message, duration_secs) = validate_pomodoro(&message, duration_secs)?;
        let now = now_unix_ms();
        let pomodoro = PomodoroState {
            message,
            started_at_unix_ms: now,
            ends_at_unix_ms: now.saturating_add(duration_secs.saturating_mul(1000)),
        };
        let ends_at_unix_ms = pomodoro.ends_at_unix_ms;
        // Durable before visible: a restart between state-set and save would
        // otherwise silently drop focus mode.
        self.inbox.save_persisted_pomodoro(&pomodoro).await?;
        self.state.pomodoro = Some(pomodoro);
        self.notify_overlay_reset();

        let sender = handle.sender.clone();
        self.pomodoro_timer.arm(
            ends_at_unix_ms,
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(duration_secs)).await;
                let _ = sender.send(ChatCommand::ExpirePomodoro).await;
            }),
        );

        self.snapshot_with_overlay().await
    }

    async fn stop_pomodoro(&mut self) -> Result<ChatInboxSnapshot> {
        self.clear_pomodoro().await?;
        self.snapshot_with_overlay().await
    }

    async fn start_poll(
        &mut self,
        question: String,
        options: Vec<String>,
        results_secs: u64,
    ) -> Result<ChatInboxSnapshot> {
        anyhow::ensure!(self.active_poll().is_none(), "A poll is already active");
        let (question, options, results_secs) = validate_poll(&question, &options, results_secs)?;
        self.poll_results_secs = results_secs;
        let now = now_unix_ms();
        let poll = PollState {
            question,
            options: options
                .into_iter()
                .enumerate()
                .map(|(index, label)| PollOption {
                    number: u8::try_from(index + 1).expect("validated poll option count"),
                    label,
                    votes: 0,
                })
                .collect(),
            started_at_unix_ms: now,
            phase: PollPhase::Active,
        };
        // Poll rows are singletons (id = 1) while votes carry poll_id = 1, so
        // stale votes from a previous poll must be dropped before saving.
        self.inbox.clear_poll_votes().await?;
        self.inbox.save_persisted_poll(&poll).await?;
        self.state.poll = Some(poll);
        self.notify_overlay_reset();
        self.snapshot_with_overlay().await
    }

    async fn stop_poll(&mut self, handle: &ChatHandle) -> Result<ChatInboxSnapshot> {
        let Some(poll) = self.state.poll.as_mut() else {
            return self.snapshot_with_overlay().await;
        };
        if !poll.is_active() {
            return self.snapshot_with_overlay().await;
        }
        let stopped_at = now_unix_ms();
        let results_ends_at_unix_ms =
            stopped_at.saturating_add(self.poll_results_secs.saturating_mul(1000));
        poll.phase = PollPhase::ShowingResults {
            stopped_at_unix_ms: stopped_at,
            results_ends_at_unix_ms,
        };
        self.inbox.save_persisted_poll(poll).await?;
        let sender = handle.sender.clone();
        let results_secs = self.poll_results_secs;
        self.poll_timer.arm(
            results_ends_at_unix_ms,
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(results_secs)).await;
                let _ = sender.send(ChatCommand::ExpirePollResults).await;
            }),
        );
        self.notify_overlay_reset();
        self.snapshot_with_overlay().await
    }

    async fn handle_apply_config(
        &mut self,
        chat: &ChatSettings,
        handle: &ChatHandle,
    ) -> Result<()> {
        // Keep the in-flight poll's results duration stable: only pick up the
        // configured value when no poll is actively collecting votes.
        if self
            .state
            .poll
            .as_ref()
            .is_none_or(|poll| !poll.is_active())
        {
            self.poll_results_secs = chat.poll_results_seconds;
        }
        let overlay_changed = self
            .inbox
            .apply_queue_settings(chat.queue_mode, chat.queue_capacity)
            .await?;
        self.spam_window
            .set_window(Duration::from_secs(chat.spam_window_secs));
        if overlay_changed {
            self.notify_overlay_reset();
        }

        if let Some(task) = self.twitch_task.take() {
            task.abort();
            let _ = task.await;
        }

        if let Some(channel) = chat
            .twitch_channel
            .as_ref()
            .filter(|value| !value.trim().is_empty())
            .map(|value| value.trim().trim_start_matches('#').to_ascii_lowercase())
        {
            let handle_clone = handle.clone();
            let task = tokio::spawn(twitch::run(handle_clone, channel.clone()));
            self.twitch_task = Some(task);
            tracing::info!(channel, "Twitch anonymous IRC ingest configured");
        }

        self.configure_youtube(chat, handle).await;
        Ok(())
    }

    async fn configure_youtube(&mut self, chat: &ChatSettings, handle: &ChatHandle) {
        if let Some(task) = self.youtube_task.take() {
            task.abort();
            let _ = task.await;
        }
        self.state.youtube_status = None;
        self.state_tx.send_replace(self.state.clone());

        let target = resolve_youtube_target(chat);

        let Some(target) = target else {
            return;
        };

        if !chat.youtube_polling_enabled {
            let status = YouTubeIngestStatus {
                state: YouTubeIngestState::Off,
                detail: "Polling is off. Turn it on when the YouTube stream is live.".into(),
                ..YouTubeIngestStatus::default()
            };
            self.state.youtube_status = Some(status);
            self.notify_changed();
            tracing::info!("YouTube live chat polling is off");
            return;
        }

        let oauth_config = resolve_youtube_oauth(&self.config_rx.borrow(), &self.oauth);
        let handle_clone = handle.clone();
        let task = tokio::spawn(youtube::run(
            self.http_client.clone(),
            handle_clone,
            YouTubeChatConfig {
                target,
                min_poll_interval: Duration::from_secs(chat.youtube_min_poll_interval_secs),
                adaptive_polling: chat.youtube_adaptive_polling,
                oauth: oauth_config,
                stream_status: Some(self.stream_status.clone()),
            },
        ));
        self.youtube_task = Some(task);
        tracing::info!("YouTube live chat ingest configured");
    }
}

fn resolve_youtube_oauth(
    config: &crate::config::AppConfig,
    oauth: &crate::oauth::OAuthManager,
) -> Option<YouTubeOAuthConfig> {
    let mut found = None;
    for target in &config.targets {
        if let crate::config::TargetPlatform::YouTube { .. } = &target.platform {
            found = target
                .platform
                .oauth_credentials()
                .map(|(id, secret)| YouTubeOAuthConfig {
                    target_id: target.id.clone(),
                    client_id: id.to_string(),
                    client_secret: secret.to_string(),
                    oauth: oauth.clone(),
                });
        }
    }
    found
}

fn resolve_youtube_target(chat: &ChatSettings) -> Option<YouTubeChatTarget> {
    chat.youtube_live_chat_id
        .as_ref()
        .filter(|value| !value.trim().is_empty())
        .cloned()
        .map(YouTubeChatTarget::LiveChat)
        .or_else(|| {
            chat.youtube_video_id
                .as_ref()
                .filter(|value| !value.trim().is_empty())
                .cloned()
                .map(YouTubeChatTarget::Video)
        })
        .or_else(|| {
            chat.youtube_channel_id
                .as_ref()
                .filter(|value| !value.trim().is_empty())
                .cloned()
                .map(YouTubeChatTarget::Channel)
        })
}

/// Lightweight, cloneable handle to the ChatActor for lock-free reads and async command dispatch.
#[derive(Clone)]
pub struct ChatHandle {
    instance_id: u64,
    sender: mpsc::Sender<ChatCommand>,
    state_rx: watch::Receiver<ChatState>,
    memory_revision_rx: watch::Receiver<u64>,
    overlay_tx: broadcast::Sender<ChatOverlayChange>,
    metrics: Arc<Metrics>,
    telemetry: Option<Arc<crate::telemetry::Telemetry>>,
    test_message_sequence: Arc<AtomicU64>,
    memory_queries: Arc<AtomicU64>,
    automation: automations::AutomationEngine,
}

impl ChatHandle {
    pub fn with_telemetry(mut self, telemetry: Arc<crate::telemetry::Telemetry>) -> Self {
        self.telemetry = Some(telemetry);
        self
    }
    pub fn subscribe_alerts(&self) -> tokio::sync::broadcast::Receiver<automations::alerts::Alert> {
        self.automation.subscribe_alerts()
    }

    pub async fn test_automation(
        &self,
        trigger: automations::AutomationTrigger,
        pattern: String,
        script: String,
        text: String,
        send_outbound: bool,
    ) -> Result<Option<automations::DraftResult>> {
        self.automation
            .test_draft(trigger, pattern, script, text, send_outbound)
            .await
    }

    pub async fn process_webhook(&self, webhook: automations::IncomingWebhook) -> Result<bool> {
        self.call(
            |respond_to| ChatCommand::ProcessWebhook {
                webhook,
                respond_to,
            },
            "Chat actor dropped webhook automation response",
        )
        .await
    }

    pub async fn process_internal_event(&self, event: automations::InternalEvent) -> Result<bool> {
        self.call(
            |respond_to| ChatCommand::ProcessInternalEvent { event, respond_to },
            "Chat actor dropped internal event automation response",
        )
        .await
    }

    pub async fn save_automation(
        &self,
        id: Option<u64>,
        definition: automations::AutomationDefinition,
    ) -> Result<()> {
        self.call(
            |respond_to| ChatCommand::SaveAutomation {
                id,
                definition,
                respond_to,
            },
            "Chat actor dropped automation response",
        )
        .await
    }
    pub async fn toggle_automation(&self, id: u64, enabled: bool) -> Result<()> {
        self.call(
            |respond_to| ChatCommand::ToggleAutomation {
                id,
                enabled,
                respond_to,
            },
            "Chat actor dropped automation response",
        )
        .await
    }
    pub async fn delete_automation(&self, id: u64) -> Result<()> {
        self.call(
            |respond_to| ChatCommand::DeleteAutomation { id, respond_to },
            "Chat actor dropped automation response",
        )
        .await
    }
    pub async fn automations(&self) -> Result<automations::AutomationSnapshot> {
        self.call(
            |respond_to| ChatCommand::AutomationSnapshot { respond_to },
            "Chat actor dropped automation response",
        )
        .await
    }
    pub async fn automation_memory(&self) -> Result<Vec<automations::AutomationMemoryGroup>> {
        self.memory_queries.fetch_add(1, Ordering::Relaxed);
        self.call(
            |respond_to| ChatCommand::AutomationMemory { respond_to },
            "Chat actor dropped automation memory response",
        )
        .await
    }

    pub fn automation_memory_queries(&self) -> u64 {
        self.memory_queries.load(Ordering::Relaxed)
    }
    pub async fn notify_changed(&self) -> Result<()> {
        self.call(
            |respond_to| ChatCommand::NotifyChanged { respond_to },
            "Chat actor dropped notification response",
        )
        .await
    }

    pub async fn spawn(
        path: &Path,
        capacity: usize,
        poll_results_secs: u64,
        http_client: Client,
        metrics: Arc<Metrics>,
        stream_status: watch::Receiver<crate::server::preview::StreamStatus>,
    ) -> Result<Self> {
        let inbox = ChatInbox::open(path, capacity).await?;
        let (_, config_rx) = watch::channel(Arc::new(crate::config::AppConfig::default()));
        let oauth = crate::oauth::OAuthManager::new(inbox.database.clone(), http_client.clone());
        Self::spawn_with_inbox(
            inbox,
            poll_results_secs,
            http_client,
            metrics,
            stream_status,
            config_rx,
            oauth,
        )
        .await
    }

    pub async fn spawn_with_database(
        database: toasty::Db,
        capacity: usize,
        poll_results_secs: u64,
        http_client: Client,
        metrics: Arc<Metrics>,
        stream_status: watch::Receiver<crate::server::preview::StreamStatus>,
        config_rx: watch::Receiver<Arc<crate::config::AppConfig>>,
    ) -> Result<Self> {
        let oauth = crate::oauth::OAuthManager::new(database.clone(), http_client.clone());
        Self::spawn_with_database_and_oauth(
            database,
            capacity,
            poll_results_secs,
            http_client,
            metrics,
            stream_status,
            config_rx,
            oauth,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn spawn_with_database_and_oauth(
        database: toasty::Db,
        capacity: usize,
        poll_results_secs: u64,
        http_client: Client,
        metrics: Arc<Metrics>,
        stream_status: watch::Receiver<crate::server::preview::StreamStatus>,
        config_rx: watch::Receiver<Arc<crate::config::AppConfig>>,
        oauth: crate::oauth::OAuthManager,
    ) -> Result<Self> {
        let inbox = ChatInbox::from_database(database, capacity).await?;
        Self::spawn_with_inbox(
            inbox,
            poll_results_secs,
            http_client,
            metrics,
            stream_status,
            config_rx,
            oauth,
        )
        .await
    }

    async fn spawn_with_inbox(
        inbox: ChatInbox,
        poll_results_secs: u64,
        http_client: Client,
        metrics: Arc<Metrics>,
        stream_status: watch::Receiver<crate::server::preview::StreamStatus>,
        config_rx: watch::Receiver<Arc<crate::config::AppConfig>>,
        oauth: crate::oauth::OAuthManager,
    ) -> Result<Self> {
        let (state_tx, state_rx) = watch::channel(ChatState::default());
        let (memory_revision_tx, memory_revision_rx) = watch::channel(0u64);
        let (overlay_tx, _) = broadcast::channel(OVERLAY_CHANGE_CHANNEL_CAPACITY);
        let (sender, receiver) = mpsc::channel(ACTOR_COMMAND_CAPACITY);

        let automation = automations::AutomationEngine::new(
            inbox.database.clone(),
            stream_status.clone(),
            config_rx.clone(),
            http_client.clone(),
        );
        let handle = Self {
            instance_id: NEXT_CHAT_HANDLE_ID.fetch_add(1, Ordering::Relaxed),
            sender,
            state_rx,
            memory_revision_rx,
            overlay_tx: overlay_tx.clone(),
            metrics,
            telemetry: None,
            test_message_sequence: Arc::new(AtomicU64::new(1)),
            memory_queries: Arc::new(AtomicU64::new(0)),
            automation: automation.clone(),
        };

        // Rehydrate focus mode persisted before a restart, if it has not
        // expired while the process was down, and re-arm its expiry timer.
        let mut state = ChatState::default();
        let mut pomodoro_timer = ExpiryTimer::Idle;
        let mut poll_timer = ExpiryTimer::Idle;
        if let Some(pomodoro) = inbox.load_persisted_pomodoro().await? {
            let ends_at_unix_ms = pomodoro.ends_at_unix_ms;
            let remaining_ms = ends_at_unix_ms.saturating_sub(now_unix_ms());
            if remaining_ms > 0 {
                state.pomodoro = Some(pomodoro);
                let timer_sender = handle.sender.clone();
                pomodoro_timer.arm(
                    ends_at_unix_ms,
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(remaining_ms)).await;
                        let _ = timer_sender.send(ChatCommand::ExpirePomodoro).await;
                    }),
                );
                tracing::info!("Restored active pomodoro focus mode after restart");
            }
        }
        if let Some(poll) = inbox.load_persisted_poll().await? {
            match poll.phase {
                PollPhase::ShowingResults {
                    results_ends_at_unix_ms,
                    ..
                } => {
                    let remaining_ms = results_ends_at_unix_ms.saturating_sub(now_unix_ms());
                    if remaining_ms > 0 {
                        state.poll = Some(poll);
                        let timer_sender = handle.sender.clone();
                        poll_timer.arm(
                            results_ends_at_unix_ms,
                            tokio::spawn(async move {
                                tokio::time::sleep(Duration::from_millis(remaining_ms)).await;
                                let _ = timer_sender.send(ChatCommand::ExpirePollResults).await;
                            }),
                        );
                    }
                }
                PollPhase::Active => {
                    state.poll = Some(poll);
                }
            }
        }
        state_tx.send_replace(state.clone());

        let actor = ChatActor {
            inbox,
            spam_window: SpamWindow::new(Duration::from_secs(30)),
            automation,
            twitch_task: None,
            youtube_task: None,
            pomodoro_timer,
            poll_timer,
            poll_results_secs,
            state,
            state_tx,
            memory_revision: 0,
            memory_revision_tx,
            overlay_tx,
            http_client,
            stream_status,
            config_rx,
            oauth,
        };

        let handle_for_actor = handle.clone();
        tokio::spawn(async move {
            actor.run(receiver, handle_for_actor).await;
        });

        Ok(handle)
    }

    pub async fn enqueue(&self, message: IncomingChatMessage) -> Result<EnqueueOutcome> {
        self.call(
            |respond_to| ChatCommand::Enqueue {
                message,
                respond_to,
            },
            "Chat actor dropped enqueue response",
        )
        .await
    }

    pub async fn enqueue_test(
        &self,
        request: Option<TestChatMessageRequest>,
    ) -> Result<EnqueueOutcome> {
        let seq = self.test_message_sequence.fetch_add(1, Ordering::Relaxed);
        let sample = SAMPLE_TEST_MESSAGES[(seq as usize) % SAMPLE_TEST_MESSAGES.len()];
        let req = request.unwrap_or_default();

        let source = req.source.unwrap_or(sample.0);

        let author = req
            .author
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| sample.1.to_string());

        let text = req
            .text
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("{} (#{})", sample.2, seq + 1));

        let message = IncomingChatMessage {
            source,
            external_id: format!("test-{}-{}", now_unix_ms(), seq),
            author,
            user_id: req.user_id,
            text,
            parts: Vec::new(),
            avatar_url: req.avatar_url,
            sent_at: None,
        };

        self.enqueue(message).await
    }

    pub async fn acknowledge(&self, expected_id: u64) -> Result<bool> {
        self.call(
            |respond_to| ChatCommand::Acknowledge {
                expected_id,
                respond_to,
            },
            "Chat actor dropped acknowledge response",
        )
        .await
    }

    pub async fn clear_messages(&self) -> Result<()> {
        self.call(
            |respond_to| ChatCommand::ClearMessages { respond_to },
            "Chat actor dropped clear_messages response",
        )
        .await
    }

    pub async fn snapshot(&self) -> Result<ChatInboxSnapshot> {
        self.call(
            |respond_to| ChatCommand::Snapshot { respond_to },
            "Chat actor dropped snapshot response",
        )
        .await
    }

    pub async fn overlay_snapshot(&self) -> Result<ChatInboxSnapshot> {
        self.call(
            |respond_to| ChatCommand::OverlaySnapshot { respond_to },
            "Chat actor dropped overlay snapshot response",
        )
        .await
    }

    pub async fn apply_config(&self, config: ChatSettings) -> Result<()> {
        self.call(
            |respond_to| ChatCommand::ApplyConfig { config, respond_to },
            "Chat actor dropped apply_config response",
        )
        .await
    }

    pub async fn set_youtube_polling(&self, config: ChatSettings) -> Result<()> {
        self.call(
            |respond_to| ChatCommand::SetYouTubePolling { config, respond_to },
            "Chat actor dropped set_youtube_polling response",
        )
        .await
    }

    pub async fn start_pomodoro(
        &self,
        message: String,
        duration_secs: u64,
    ) -> Result<ChatInboxSnapshot> {
        self.call(
            |respond_to| ChatCommand::StartPomodoro {
                message,
                duration_secs,
                respond_to,
            },
            "Chat actor dropped start_pomodoro response",
        )
        .await
    }

    pub async fn stop_pomodoro(&self) -> Result<ChatInboxSnapshot> {
        self.call(
            |respond_to| ChatCommand::StopPomodoro { respond_to },
            "Chat actor dropped stop_pomodoro response",
        )
        .await
    }

    pub async fn start_poll(
        &self,
        question: String,
        options: Vec<String>,
        results_secs: u64,
    ) -> Result<ChatInboxSnapshot> {
        self.call(
            |respond_to| ChatCommand::StartPoll {
                question,
                options,
                results_secs,
                respond_to,
            },
            "Chat actor dropped start_poll response",
        )
        .await
    }

    pub async fn stop_poll(&self) -> Result<ChatInboxSnapshot> {
        self.call(
            |respond_to| ChatCommand::StopPoll { respond_to },
            "Chat actor dropped stop_poll response",
        )
        .await
    }

    pub async fn clear_poll(&self) -> Result<ChatInboxSnapshot> {
        self.call(
            |respond_to| ChatCommand::ClearPoll { respond_to },
            "Chat actor dropped clear_poll response",
        )
        .await
    }

    async fn call<T>(
        &self,
        command: impl FnOnce(oneshot::Sender<Result<T>>) -> ChatCommand,
        response_context: &'static str,
    ) -> Result<T> {
        let (respond_to, response) = oneshot::channel();
        self.sender
            .send(command(respond_to))
            .await
            .map_err(|_| anyhow::anyhow!("Chat actor stopped"))?;
        response.await.context(response_context)?
    }

    pub fn record_chat_error(&self) {
        if let Some(telemetry) = &self.telemetry {
            telemetry.record_chat_error();
        }
    }

    pub fn update_youtube_status(
        &self,
        state: YouTubeIngestState,
        detail: impl Into<String>,
        last_success_at_unix_ms: Option<u64>,
        newly_received: Option<u64>,
    ) {
        if state == YouTubeIngestState::Error {
            self.record_chat_error();
        }
        let _ = self.sender.try_send(ChatCommand::UpdateYouTubeStatus {
            state,
            detail: detail.into(),
            last_success_at_unix_ms,
            newly_received,
        });
    }

    pub fn instance_id(&self) -> u64 {
        self.instance_id
    }

    pub fn overlay_revision(&self) -> u64 {
        self.state_rx.borrow().overlay_revision
    }

    pub fn subscribe_changes(&self) -> watch::Receiver<ChatState> {
        self.state_rx.clone()
    }

    pub fn automation_memory_revision(&self) -> u64 {
        *self.memory_revision_rx.borrow()
    }

    pub fn subscribe_automation_memory_changes(&self) -> watch::Receiver<u64> {
        self.memory_revision_rx.clone()
    }

    pub fn subscribe_overlay_changes(&self) -> broadcast::Receiver<ChatOverlayChange> {
        self.overlay_tx.subscribe()
    }
}

impl YouTubeChatSink for ChatHandle {
    fn enqueue(
        &self,
        message: IncomingChatMessage,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<EnqueueOutcome>> + Send + '_>>
    {
        Box::pin(self.enqueue(message))
    }

    fn update_youtube_status(
        &self,
        state: YouTubeIngestState,
        detail: String,
        last_success_at_unix_ms: Option<u64>,
        newly_received: Option<u64>,
    ) {
        self.update_youtube_status(state, detail, last_success_at_unix_ms, newly_received);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_DATABASE_ID: AtomicU64 = AtomicU64::new(1);

    async fn inbox(capacity: usize) -> ChatInbox {
        let path = database_path();
        ChatInbox::open(&path, capacity).await.unwrap()
    }

    fn message(source: &str, external_id: &str, text: &str) -> IncomingChatMessage {
        IncomingChatMessage {
            source: source.parse().unwrap(),
            external_id: external_id.into(),
            author: "Viewer".into(),
            user_id: None,
            text: text.into(),
            parts: Vec::new(),
            avatar_url: None,
            sent_at: None,
        }
    }

    fn database_path() -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "rtmp-proxy-chat-test-{}-{}-{}.sqlite3",
            std::process::id(),
            TEST_DATABASE_ID.fetch_add(1, Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ))
    }

    #[tokio::test]
    async fn acknowledge_advances_one_message_at_a_time() {
        let mut inbox = inbox(3).await;
        inbox
            .enqueue(message("twitch", "1", "first"))
            .await
            .unwrap();
        inbox
            .enqueue(message("youtube", "2", "second"))
            .await
            .unwrap();

        let first = inbox.snapshot().await.unwrap();
        assert_eq!(first.messages[0].text, "first");
        assert_eq!(first.queued, 2);
        assert!(inbox.acknowledge(1).await.unwrap());

        let second = inbox.snapshot().await.unwrap();
        assert_eq!(second.messages[0].text, "second");
        assert_eq!(second.queued, 1);
    }

    #[tokio::test]
    async fn snapshot_shows_the_first_ten_messages() {
        let path = database_path();
        let mut inbox = ChatInbox::open(&path, 12).await.unwrap();
        for id in 1..=11 {
            inbox
                .enqueue(message("twitch", &id.to_string(), &format!("message {id}")))
                .await
                .unwrap();
        }

        let snapshot = inbox.snapshot().await.unwrap();
        assert_eq!(snapshot.queued, 11);
        assert_eq!(snapshot.messages.len(), 10);
        assert_eq!(snapshot.messages[0].text, "message 1");
        assert_eq!(snapshot.messages[9].text, "message 10");
        assert!(inbox.acknowledge(snapshot.messages[0].id).await.unwrap());
        assert_eq!(
            inbox.snapshot().await.unwrap().messages[0].text,
            "message 2"
        );
        drop(inbox);
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn stale_acknowledgement_cannot_clear_a_newer_message() {
        let mut inbox = inbox(3).await;
        inbox
            .enqueue(message("twitch", "1", "first"))
            .await
            .unwrap();
        inbox
            .enqueue(message("twitch", "2", "second"))
            .await
            .unwrap();
        assert!(inbox.acknowledge(1).await.unwrap());
        assert!(!inbox.acknowledge(1).await.unwrap());
        assert_eq!(inbox.snapshot().await.unwrap().messages[0].text, "second");
    }

    #[tokio::test]
    async fn duplicate_platform_message_is_ignored_after_acknowledgement() {
        let mut inbox = inbox(3).await;
        assert_eq!(
            inbox
                .enqueue(message("twitch", "same", "first"))
                .await
                .unwrap(),
            EnqueueOutcome::Accepted
        );
        assert!(inbox.acknowledge(1).await.unwrap());
        assert_eq!(
            inbox
                .enqueue(message("twitch", "same", "duplicate"))
                .await
                .unwrap(),
            EnqueueOutcome::Duplicate
        );
        assert!(inbox.snapshot().await.unwrap().messages.is_empty());
    }

    #[tokio::test]
    async fn full_queue_keeps_current_and_most_recent_waiting_messages() {
        let mut inbox = inbox(3).await;
        inbox
            .enqueue(message("twitch", "1", "current"))
            .await
            .unwrap();
        inbox
            .enqueue(message("twitch", "2", "old waiting"))
            .await
            .unwrap();
        inbox
            .enqueue(message("youtube", "3", "newer waiting"))
            .await
            .unwrap();
        inbox
            .enqueue(message("x", "4", "newest waiting"))
            .await
            .unwrap();

        assert_eq!(inbox.snapshot().await.unwrap().messages[0].text, "current");
        assert_eq!(inbox.snapshot().await.unwrap().queued, 3);
        assert_eq!(inbox.snapshot().await.unwrap().dropped, 1);
        assert!(inbox.acknowledge(1).await.unwrap());
        assert_eq!(
            inbox.snapshot().await.unwrap().messages[0].text,
            "newer waiting"
        );
    }

    #[tokio::test]
    async fn sqlite_queue_survives_reopening() {
        let path = database_path();
        {
            let mut inbox = ChatInbox::open(&path, 3).await.unwrap();
            inbox
                .enqueue(message("youtube", "persisted", "still here"))
                .await
                .unwrap();
        }
        {
            let inbox = ChatInbox::open(&path, 3).await.unwrap();
            assert_eq!(
                inbox.snapshot().await.unwrap().messages[0].text,
                "still here"
            );
        }
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn sqlite_queue_persists_youtube_emoji_parts() {
        let path = database_path();
        {
            let mut inbox = ChatInbox::open(&path, 3).await.unwrap();
            let mut message = message("youtube", "emoji", "Hello customEmoji");
            message.parts = vec![
                ChatMessagePart::Text("Hello ".into()),
                ChatMessagePart::Emoji {
                    alt: "customEmoji".into(),
                    url: "https://example.com/custom-emoji.png".into(),
                },
            ];
            inbox.enqueue(message).await.unwrap();
        }
        {
            let inbox = ChatInbox::open(&path, 3).await.unwrap();
            assert_eq!(
                inbox.snapshot().await.unwrap().messages[0].parts,
                vec![
                    ChatMessagePart::Text("Hello ".into()),
                    ChatMessagePart::Emoji {
                        alt: "customEmoji".into(),
                        url: "https://example.com/custom-emoji.png".into(),
                    },
                ]
            );
        }
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn reducing_capacity_preserves_current_and_newest_waiting_messages() {
        let path = database_path();
        {
            let mut inbox = ChatInbox::open(&path, 4).await.unwrap();
            inbox
                .enqueue(message("twitch", "1", "current"))
                .await
                .unwrap();
            inbox
                .enqueue(message("twitch", "2", "oldest"))
                .await
                .unwrap();
            inbox
                .enqueue(message("twitch", "3", "newer"))
                .await
                .unwrap();
            inbox
                .enqueue(message("twitch", "4", "newest"))
                .await
                .unwrap();
        }
        {
            let mut inbox = ChatInbox::open(&path, 2).await.unwrap();
            let snapshot = inbox.snapshot().await.unwrap();
            assert_eq!(snapshot.messages[0].text, "current");
            assert_eq!(snapshot.queued, 2);
            assert_eq!(snapshot.dropped, 2);
            assert!(inbox.acknowledge(1).await.unwrap());
            assert_eq!(inbox.snapshot().await.unwrap().messages[0].text, "newest");
        }
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn opens_after_the_configuration_store_on_the_same_database() {
        let path = database_path();
        let _ = crate::config::ConfigStore::open(&path).await.unwrap();
        let mut inbox = ChatInbox::open(&path, 2).await.unwrap();
        assert_eq!(
            inbox
                .enqueue(message("twitch", "shared-db", "works"))
                .await
                .unwrap(),
            EnqueueOutcome::Accepted
        );
        assert_eq!(inbox.snapshot().await.unwrap().messages[0].text, "works");
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn chat_handle_actor_processes_commands() {
        let path = database_path();
        let handle = ChatHandle::spawn(
            &path,
            5,
            crate::config::default_poll_results_seconds(),
            Client::new(),
            Arc::new(Metrics::default()),
            watch::channel(crate::server::preview::StreamStatus {
                state: crate::server::preview::StreamState::Offline,
            })
            .1,
        )
        .await
        .unwrap();
        let mut rev_rx = handle.subscribe_changes();

        let outcome = handle
            .enqueue(message("twitch", "actor-1", "hello actor"))
            .await
            .unwrap();
        assert_eq!(outcome, EnqueueOutcome::Accepted);

        rev_rx.changed().await.unwrap();
        let snapshot = handle.snapshot().await.unwrap();
        assert_eq!(snapshot.messages.len(), 1);
        assert_eq!(snapshot.messages[0].text, "hello actor");

        let ack = handle.acknowledge(snapshot.messages[0].id).await.unwrap();
        assert!(ack);
        let snapshot2 = handle.snapshot().await.unwrap();
        assert_eq!(snapshot2.messages.len(), 0);

        handle.update_youtube_status(
            YouTubeIngestState::Polling,
            "stale update",
            Some(12345),
            Some(2),
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(rev_rx.borrow().youtube_status.is_none());

        let settings = ChatSettings {
            youtube_api_key: Some("api-key".into()),
            youtube_live_chat_id: Some("live-chat-id".into()),
            youtube_polling_enabled: false,
            ..ChatSettings::default()
        };
        handle.set_youtube_polling(settings).await.unwrap();
        let status = rev_rx.borrow().youtube_status.clone().unwrap();
        assert_eq!(status.state, YouTubeIngestState::Off);

        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn youtube_control_does_not_restart_twitch() {
        let actor_path = database_path();
        let handle_path = database_path();
        let inbox = ChatInbox::open(&actor_path, 5).await.unwrap();
        let (state_tx, _) = watch::channel(ChatState::default());
        let handle = ChatHandle::spawn(
            &handle_path,
            5,
            crate::config::default_poll_results_seconds(),
            Client::new(),
            Arc::new(Metrics::default()),
            watch::channel(crate::server::preview::StreamStatus {
                state: crate::server::preview::StreamState::Offline,
            })
            .1,
        )
        .await
        .unwrap();
        let test_stream_status = watch::channel(crate::server::preview::StreamStatus {
            state: crate::server::preview::StreamState::Offline,
        })
        .1;
        let test_config_rx = watch::channel(Arc::new(crate::config::AppConfig::default())).1;
        let test_oauth = crate::oauth::OAuthManager::new(inbox.database.clone(), Client::new());
        let mut actor = ChatActor {
            spam_window: SpamWindow::new(Duration::from_secs(30)),
            automation: automations::AutomationEngine::new(
                inbox.database.clone(),
                test_stream_status.clone(),
                test_config_rx.clone(),
                Client::new(),
            ),
            inbox,
            twitch_task: None,
            youtube_task: None,
            pomodoro_timer: ExpiryTimer::Idle,
            poll_timer: ExpiryTimer::Idle,
            poll_results_secs: crate::config::default_poll_results_seconds(),
            state: ChatState::default(),
            state_tx,
            memory_revision: 0,
            memory_revision_tx: watch::channel(0u64).0,
            overlay_tx: broadcast::channel(OVERLAY_CHANGE_CHANNEL_CAPACITY).0,
            http_client: Client::new(),
            stream_status: test_stream_status,
            config_rx: test_config_rx,
            oauth: test_oauth,
        };

        let twitch_task = tokio::spawn(std::future::pending());
        let twitch_abort = twitch_task.abort_handle();
        actor.twitch_task = Some(twitch_task);
        let youtube_task = tokio::spawn(std::future::pending());
        let youtube_abort = youtube_task.abort_handle();
        actor.youtube_task = Some(youtube_task);
        actor
            .configure_youtube(&ChatSettings::default(), &handle)
            .await;
        tokio::task::yield_now().await;
        assert!(!twitch_abort.is_finished());
        assert!(youtube_abort.is_finished());

        drop(actor);
        std::fs::remove_file(actor_path).unwrap();
        std::fs::remove_file(handle_path).unwrap();
    }

    #[tokio::test]
    async fn enqueue_test_generates_valid_messages_and_can_be_acknowledged() {
        let path = database_path();
        let handle = ChatHandle::spawn(
            &path,
            5,
            crate::config::default_poll_results_seconds(),
            Client::new(),
            Arc::new(Metrics::default()),
            watch::channel(crate::server::preview::StreamStatus {
                state: crate::server::preview::StreamState::Offline,
            })
            .1,
        )
        .await
        .unwrap();

        let outcome = handle.enqueue_test(None).await.unwrap();
        assert_eq!(outcome, EnqueueOutcome::Accepted);

        let snapshot = handle.snapshot().await.unwrap();
        assert_eq!(snapshot.messages.len(), 1);
        let first_id = snapshot.messages[0].id;
        assert!(handle.acknowledge(first_id).await.unwrap());

        let snapshot_after = handle.snapshot().await.unwrap();
        assert_eq!(snapshot_after.messages.len(), 0);

        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn pomodoro_validation_rejects_bad_durations_and_long_messages() {
        assert!(validate_pomodoro("focus", 30).is_err());
        assert!(validate_pomodoro("focus", POMODORO_MAX_DURATION_SECS + 1).is_err());
        assert!(
            validate_pomodoro("x".repeat(POMODORO_MAX_MESSAGE_CHARS + 1).as_str(), 600).is_err()
        );
        let (message, secs) = validate_pomodoro("  deep work  ", 25 * 60).unwrap();
        assert_eq!((message.as_str(), secs), ("deep work", 1500));
        let (defaulted, _) = validate_pomodoro("   ", 25 * 60).unwrap();
        assert_eq!(defaulted, POMODORO_DEFAULT_MESSAGE);
    }

    #[test]
    fn poll_validation_requires_a_question_and_two_to_six_options() {
        assert!(validate_poll("question", &["one".into()], 15).is_err());
        assert!(validate_poll("", &["one".into(), "two".into()], 15).is_err());
        assert!(validate_poll("question", &["one".into(), "two".into()], 0).is_err());
        let (question, options, results_secs) =
            validate_poll(" question ", &[" one ".into(), "two".into()], 20).unwrap();
        assert_eq!(
            (question, options, results_secs),
            ("question".into(), vec!["one".into(), "two".into()], 20)
        );
    }

    #[tokio::test]
    async fn poll_counts_one_vote_per_platform_author_and_allows_changes() {
        let path = database_path();
        let handle = ChatHandle::spawn(
            &path,
            5,
            crate::config::default_poll_results_seconds(),
            Client::new(),
            Arc::new(Metrics::default()),
            watch::channel(crate::server::preview::StreamStatus {
                state: crate::server::preview::StreamState::Offline,
            })
            .1,
        )
        .await
        .unwrap();
        handle
            .start_poll("Choose".into(), vec!["One".into(), "Two".into()], 15)
            .await
            .unwrap();

        handle
            .enqueue(message("twitch", "vote-1", "1"))
            .await
            .unwrap();
        let first = handle.snapshot().await.unwrap();
        assert_eq!(first.poll.as_ref().unwrap().options[0].votes, 1);
        assert_eq!(first.queued, 0, "vote messages should not enter the inbox");

        handle
            .enqueue(message("twitch", "vote-2", "2"))
            .await
            .unwrap();
        let changed = handle.snapshot().await.unwrap();
        let options = &changed.poll.as_ref().unwrap().options;
        assert_eq!(options[0].votes, 0);
        assert_eq!(options[1].votes, 1);

        assert_eq!(
            handle
                .enqueue(message("twitch", "vote-2", "1"))
                .await
                .unwrap(),
            EnqueueOutcome::Duplicate
        );
        let unchanged = handle.snapshot().await.unwrap();
        assert_eq!(unchanged.poll.as_ref().unwrap().total_votes(), 1);

        handle.stop_poll().await.unwrap();
        assert!(
            handle
                .snapshot()
                .await
                .unwrap()
                .poll
                .unwrap()
                .stopped_at_unix_ms()
                .is_some()
        );
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn pomodoro_start_and_stop_flow_through_handle() {
        let path = database_path();
        let handle = ChatHandle::spawn(
            &path,
            5,
            crate::config::default_poll_results_seconds(),
            Client::new(),
            Arc::new(Metrics::default()),
            watch::channel(crate::server::preview::StreamStatus {
                state: crate::server::preview::StreamState::Offline,
            })
            .1,
        )
        .await
        .unwrap();

        assert!(handle.snapshot().await.unwrap().pomodoro.is_none());
        let snapshot = handle
            .start_pomodoro("deep work".into(), 25 * 60)
            .await
            .unwrap();
        let pomodoro = snapshot.pomodoro.clone().unwrap();
        assert_eq!(pomodoro.message, "deep work");
        assert!(pomodoro.ends_at_unix_ms > pomodoro.started_at_unix_ms);

        let via_snapshot = handle.snapshot().await.unwrap();
        assert_eq!(via_snapshot.pomodoro, snapshot.pomodoro);

        let stopped = handle.stop_pomodoro().await.unwrap();
        assert!(stopped.pomodoro.is_none());
        assert!(handle.snapshot().await.unwrap().pomodoro.is_none());

        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn pomodoro_survives_respawn_until_stopped() {
        let path = database_path();
        let handle = ChatHandle::spawn(
            &path,
            5,
            crate::config::default_poll_results_seconds(),
            Client::new(),
            Arc::new(Metrics::default()),
            watch::channel(crate::server::preview::StreamStatus {
                state: crate::server::preview::StreamState::Offline,
            })
            .1,
        )
        .await
        .unwrap();
        let started = handle
            .start_pomodoro("restart-proof".into(), 25 * 60)
            .await
            .unwrap();
        assert!(started.pomodoro.is_some());

        let restarted = ChatHandle::spawn(
            &path,
            5,
            crate::config::default_poll_results_seconds(),
            Client::new(),
            Arc::new(Metrics::default()),
            watch::channel(crate::server::preview::StreamStatus {
                state: crate::server::preview::StreamState::Offline,
            })
            .1,
        )
        .await
        .unwrap();
        let pomodoro = restarted.snapshot().await.unwrap().pomodoro.unwrap();
        assert_eq!(pomodoro.message, "restart-proof");
        assert_eq!(
            pomodoro.ends_at_unix_ms,
            started.pomodoro.as_ref().unwrap().ends_at_unix_ms
        );

        restarted.stop_pomodoro().await.unwrap();
        let after_stop = ChatHandle::spawn(
            &path,
            5,
            crate::config::default_poll_results_seconds(),
            Client::new(),
            Arc::new(Metrics::default()),
            watch::channel(crate::server::preview::StreamStatus {
                state: crate::server::preview::StreamState::Offline,
            })
            .1,
        )
        .await
        .unwrap();
        assert!(after_stop.snapshot().await.unwrap().pomodoro.is_none());

        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn expired_pomodoro_is_purged_on_startup() {
        let path = database_path();
        let inbox = ChatInbox::open(&path, 5).await.unwrap();
        inbox
            .save_persisted_pomodoro(&PomodoroState {
                message: "stale".into(),
                started_at_unix_ms: 1,
                ends_at_unix_ms: 2,
            })
            .await
            .unwrap();
        drop(inbox);

        let handle = ChatHandle::spawn(
            &path,
            5,
            crate::config::default_poll_results_seconds(),
            Client::new(),
            Arc::new(Metrics::default()),
            watch::channel(crate::server::preview::StreamStatus {
                state: crate::server::preview::StreamState::Offline,
            })
            .1,
        )
        .await
        .unwrap();
        assert!(handle.snapshot().await.unwrap().pomodoro.is_none());
        let reopened = ChatInbox::open(&path, 5).await.unwrap();
        assert!(reopened.load_persisted_pomodoro().await.unwrap().is_none());

        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn seen_retention_preserves_full_window_across_overflow() {
        let mut inbox = inbox(1).await; // retention = 4
        assert_eq!(
            inbox.enqueue(message("twitch", "m1", "1")).await.unwrap(),
            EnqueueOutcome::Accepted
        );
        for id in ["m2", "m3", "m4", "m5"] {
            assert_eq!(
                inbox.enqueue(message("twitch", id, id)).await.unwrap(),
                EnqueueOutcome::Dropped
            );
        }

        // Exact retention window of 4 newest IDs: m2, m3, m4, m5.
        assert_eq!(count_seen(&mut inbox.database.clone()).await.unwrap(), 4);
        assert_eq!(inbox.seen_count, 4);

        // Every ID inside the retention window must remain suppressed immediately after overflow.
        for id in ["m2", "m3", "m4", "m5"] {
            assert_eq!(
                inbox.enqueue(message("twitch", id, id)).await.unwrap(),
                EnqueueOutcome::Duplicate,
                "expected {id} to remain deduplicated inside retention window"
            );
        }

        // m1 was evicted when m5 arrived, so re-sending m1 is accepted (dropped by queue cap=1)
        // and evicts m2.
        assert_eq!(
            inbox.enqueue(message("twitch", "m1", "1")).await.unwrap(),
            EnqueueOutcome::Dropped
        );
        assert_eq!(count_seen(&mut inbox.database.clone()).await.unwrap(), 4);
        assert_eq!(
            inbox.enqueue(message("twitch", "m3", "3")).await.unwrap(),
            EnqueueOutcome::Duplicate
        );
        assert_eq!(
            inbox.enqueue(message("twitch", "m2", "2")).await.unwrap(),
            EnqueueOutcome::Dropped
        );
    }

    #[tokio::test]
    async fn seen_retention_handles_id_gaps_reopen_and_resize() {
        let path = database_path();
        let inbox = ChatInbox::open(&path, 3).await.unwrap(); // retention = 12
        let mut db = inbox.database.clone();
        // Insert gapped primary-key IDs directly to simulate gaps from deletions/rollbacks.
        for (pk, ext) in [
            (10_u64, "g1"),
            (25, "g2"),
            (40, "g3"),
            (100, "g4"),
            (150, "g5"),
            (500, "g6"),
            (999, "g7"),
            (1500, "g8"),
        ] {
            toasty::sql::statement(
                "INSERT INTO chat_seen (id, source, external_id) VALUES (?1, 'twitch', ?2)",
            )
            .bind(pk)
            .bind(ext)
            .exec(&mut db)
            .await
            .unwrap();
        }
        drop(inbox);

        // Reopen with capacity=1 (retention=4): should keep g5, g6, g7, g8.
        let mut reopened = ChatInbox::open(&path, 1).await.unwrap();
        assert_eq!(count_seen(&mut reopened.database.clone()).await.unwrap(), 4);
        assert_eq!(reopened.seen_count, 4);
        for kept in ["g5", "g6", "g7", "g8"] {
            assert_eq!(
                reopened
                    .enqueue(message("twitch", kept, kept))
                    .await
                    .unwrap(),
                EnqueueOutcome::Duplicate
            );
        }

        // Resize up to capacity=2 (retention=8), add 5 new messages -> total stays at 8 (g6..g8 + n1..n5).
        reopened.resize(2).await.unwrap();
        for ext in ["n1", "n2", "n3", "n4", "n5"] {
            assert_eq!(
                reopened.enqueue(message("twitch", ext, ext)).await.unwrap(),
                EnqueueOutcome::Accepted
            );
        }
        assert_eq!(count_seen(&mut reopened.database.clone()).await.unwrap(), 8);
        assert_eq!(reopened.seen_count, 8);
        assert_eq!(
            reopened
                .enqueue(message("twitch", "g6", "g6"))
                .await
                .unwrap(),
            EnqueueOutcome::Duplicate
        );

        // Resize down while queue_mode is off: should still trim chat_seen to retention=4 (n2..n5).
        reopened.set_queue_mode(false).await.unwrap();
        reopened.resize(1).await.unwrap();
        assert_eq!(count_seen(&mut reopened.database.clone()).await.unwrap(), 4);
        assert_eq!(reopened.seen_count, 4);
        for kept in ["n2", "n3", "n4", "n5"] {
            assert_eq!(
                reopened
                    .enqueue(message("twitch", kept, kept))
                    .await
                    .unwrap(),
                EnqueueOutcome::Duplicate
            );
        }
        // n1 was evicted by resize down.
        assert_eq!(
            reopened
                .enqueue(message("twitch", "n1", "n1"))
                .await
                .unwrap(),
            EnqueueOutcome::Accepted
        );
        assert_eq!(count_seen(&mut reopened.database.clone()).await.unwrap(), 4);

        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn poll_votes_maintain_bounded_seen_window() {
        let mut inbox = inbox(1).await; // retention = 4
        for idx in 1..=6 {
            let incoming = message("twitch", &format!("vote-{idx}"), "1");
            assert!(matches!(
                inbox.record_poll_vote(&incoming, 1).await.unwrap(),
                PollVoteOutcome::Accepted { .. }
            ));
        }

        assert_eq!(count_seen(&mut inbox.database.clone()).await.unwrap(), 4);
        assert_eq!(inbox.seen_count, 4);

        // Newest 4 votes (vote-3..=vote-6) remain deduplicated.
        for idx in 3..=6 {
            let incoming = message("twitch", &format!("vote-{idx}"), "1");
            assert!(matches!(
                inbox.record_poll_vote(&incoming, 1).await.unwrap(),
                PollVoteOutcome::Duplicate
            ));
        }
    }

    #[test]
    fn spam_window_key_preserves_source_identity_and_text_normalization() {
        let mut with_user_id = message("twitch", "1", "  Hello WORLD  ");
        with_user_id.author = "Alice".into();
        with_user_id.user_id = Some("uid-42".into());

        let mut same_user_renamed = message("twitch", "2", "hello world");
        same_user_renamed.author = "AliceRenamed".into();
        same_user_renamed.user_id = Some("uid-42".into());

        assert_eq!(
            SpamWindow::key_for(&with_user_id),
            SpamWindow::key_for(&same_user_renamed)
        );
        assert_eq!(
            SpamWindow::key_for(&with_user_id),
            (Source::Twitch, "id:uid-42".into(), "hello world".into())
        );

        let mut blank_user_id = message("twitch", "3", "  Hi ");
        blank_user_id.author = "  BoB ".into();
        blank_user_id.user_id = Some("   ".into());
        assert_eq!(
            SpamWindow::key_for(&blank_user_id),
            (Source::Twitch, "name:bob".into(), "hi".into())
        );

        let mut different_source = blank_user_id.clone();
        different_source.source = Source::YouTube;
        assert_ne!(
            SpamWindow::key_for(&blank_user_id),
            SpamWindow::key_for(&different_source)
        );
    }

    #[test]
    fn spam_window_expires_incrementally_and_preserves_window_boundary() {
        let base = Instant::now();
        let window_dur = Duration::from_secs(30);
        let mut window = SpamWindow::new(window_dur);

        for idx in 0..1_000usize {
            let key = (Source::Twitch, format!("id:{idx}"), format!("msg-{idx}"));
            let (admitted, examined) = window.admit(key, base + Duration::from_millis(idx as u64));
            assert!(admitted);
            assert!(
                examined <= 1,
                "steady-state admission before expiry should inspect at most 1 entry, got {examined}"
            );
        }
        assert_eq!(window.len(), 1_000);

        // 1ns before the oldest key (idx=0 at base) expires: still duplicate, inspects only 1 key.
        let oldest_key = (Source::Twitch, "id:0".into(), "msg-0".into());
        let (admitted, examined) = window.admit(
            oldest_key.clone(),
            base + window_dur - Duration::from_nanos(1),
        );
        assert!(!admitted);
        assert_eq!(examined, 1);
        assert_eq!(window.len(), 1_000);

        // Exactly at the window boundary: oldest key expires and is re-admitted.
        let (admitted, examined) = window.admit(oldest_key, base + window_dur);
        assert!(admitted);
        assert_eq!(examined, 2); // idx=0 popped, idx=1 stopped the scan
        assert_eq!(window.len(), 1_000);
        assert_eq!(window.active.len(), window.expiry_order.len());

        // Advance so idx=1..=250 expire together (250 keys).
        let (admitted, examined) = window.admit(
            (Source::Twitch, "id:fresh".into(), "fresh".into()),
            base + window_dur + Duration::from_millis(250),
        );
        assert!(admitted);
        assert_eq!(examined, 251); // 250 expired + 1 non-expired front
        assert_eq!(window.len(), 751);
        assert_eq!(window.active.len(), window.expiry_order.len());
    }

    #[test]
    fn spam_window_duplicates_do_not_refresh_timestamp() {
        let base = Instant::now();
        let window_dur = Duration::from_secs(30);
        let mut window = SpamWindow::new(window_dur);
        let key = (Source::Twitch, "id:1".into(), "repeat me".into());

        assert!(window.admit(key.clone(), base).0);

        // Repeated arrivals at t=15s and t=29s are rejected and must not refresh timestamp.
        assert!(!window.admit(key.clone(), base + Duration::from_secs(15)).0);
        assert!(!window.admit(key.clone(), base + Duration::from_secs(29)).0);
        // Even calling record directly on an active key must not refresh or duplicate it.
        window.record(key.clone(), base + Duration::from_secs(29));
        assert_eq!(window.len(), 1);
        assert_eq!(window.expiry_order.len(), 1);

        // At t=30s (exact original expiry), the key expires and is admitted again.
        assert!(window.admit(key, base + window_dur).0);
        assert_eq!(window.len(), 1);
        assert_eq!(window.expiry_order.len(), 1);
    }

    #[test]
    fn spam_window_handles_runtime_window_changes_and_zero_window() {
        let base = Instant::now();
        let mut window = SpamWindow::new(Duration::from_secs(30));

        let k1 = (Source::Twitch, "id:1".into(), "one".into());
        let k2 = (Source::Twitch, "id:2".into(), "two".into());
        let k3 = (Source::Twitch, "id:3".into(), "three".into());

        assert!(window.admit(k1.clone(), base).0);
        assert!(window.admit(k2.clone(), base + Duration::from_secs(5)).0);
        assert!(window.admit(k3.clone(), base + Duration::from_secs(15)).0);

        // Shrink window to 10s at t=20s: k1 (age 20s) and k2 (age 15s) expire, k3 (age 5s) stays.
        window.set_window(Duration::from_secs(10));
        assert!(!window.check_duplicate(&k1, base + Duration::from_secs(20)));
        assert!(!window.check_duplicate(&k2, base + Duration::from_secs(20)));
        assert!(window.check_duplicate(&k3, base + Duration::from_secs(20)));
        assert_eq!(window.len(), 1);

        // Grow window to 60s: k3 (inserted at t=15s) remains active at t=40s (age 25s < 60s).
        window.set_window(Duration::from_secs(60));
        assert!(window.check_duplicate(&k3, base + Duration::from_secs(40)));
        assert_eq!(window.len(), 1);

        // Shrink window to 0s: everything expires immediately and duplicates are never suppressed.
        window.set_window(Duration::ZERO);
        assert!(!window.check_duplicate(&k3, base + Duration::from_secs(40)));
        assert!(window.is_empty());
        assert!(window.admit(k3.clone(), base + Duration::from_secs(40)).0);
        assert!(window.admit(k3, base + Duration::from_secs(40)).0);
    }

    #[test]
    fn spam_window_evicts_expiring_bursts_without_retaining_stale_keys() {
        let base = Instant::now();
        let window_dur = Duration::from_secs(30);
        let mut window = SpamWindow::new(window_dur);

        // Burst 1: 1,000 keys at t=0..1s.
        for idx in 0..1_000usize {
            let key = (Source::Twitch, format!("id:b1-{idx}"), "burst".into());
            assert!(
                window
                    .admit(key, base + Duration::from_millis(idx as u64))
                    .0
            );
        }
        // Burst 2: 500 keys at t=20s..20.5s.
        for idx in 0..500usize {
            let key = (Source::YouTube, format!("id:b2-{idx}"), "burst".into());
            assert!(
                window
                    .admit(
                        key,
                        base + Duration::from_secs(20) + Duration::from_millis(idx as u64)
                    )
                    .0
            );
        }
        assert_eq!(window.len(), 1_500);
        assert_eq!(window.expiry_order.len(), 1_500);

        // At t=31s, all of burst 1 expires together; burst 2 remains intact.
        let probe = (Source::Kick, "id:probe".into(), "probe".into());
        let (admitted, examined) = window.admit(probe, base + Duration::from_secs(31));
        assert!(admitted);
        assert_eq!(examined, 1_001);
        assert_eq!(window.len(), 501);
        assert_eq!(window.expiry_order.len(), 501);

        // At t=62s, all remaining entries expire together via the whole-window clear path.
        let after = (Source::X, "id:after".into(), "after".into());
        let (admitted, examined) = window.admit(after, base + Duration::from_secs(62));
        assert!(admitted);
        assert_eq!(examined, 501);
        assert_eq!(window.len(), 1);
        assert_eq!(window.expiry_order.len(), 1);
    }
}
