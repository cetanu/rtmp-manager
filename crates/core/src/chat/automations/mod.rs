//! User-defined message patterns and scripts. Durable state and execution records are generic.
pub mod alerts;
pub mod runtime;
use crate::chat::IncomingChatMessage;
use crate::chat::util::WebhookEvent;
use crate::config::AppConfig;
use crate::util::now_unix_ms;
use anyhow::{Context, Result};
use parking_lot::RwLock;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use toasty::Executor;
use tokio::sync::watch;

static AUTOMATION_RULES_GENERATION: AtomicU64 = AtomicU64::new(1);

fn invalidate_compiled_rules() {
    AUTOMATION_RULES_GENERATION.fetch_add(1, Ordering::Release);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutomationTrigger {
    #[default]
    Chat,
    Webhook,
    Internal,
}

impl AutomationTrigger {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Webhook => "webhook",
            Self::Internal => "internal",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value.trim() {
            "" | "chat" => Ok(Self::Chat),
            "webhook" => Ok(Self::Webhook),
            "internal" => Ok(Self::Internal),
            other => anyhow::bail!("Unsupported automation trigger: {other}"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InternalEvent {
    pub event_type: String,
    pub external_id: String,
    pub payload: Value,
}

impl InternalEvent {
    pub const DEFAULT_TEST_PAYLOAD: &str = r#"{"type":"stream.started","targets":[{"name":"Twitch","public_url":"https://twitch.tv/channel"}]}"#;

    pub fn new(
        event_type: impl Into<String>,
        external_id: impl Into<String>,
        payload: Value,
    ) -> Self {
        Self {
            event_type: event_type.into(),
            external_id: external_id.into(),
            payload,
        }
    }

    pub fn from_test_payload(body: String) -> Result<Self> {
        let trimmed = body.trim();
        let payload = if trimmed.is_empty() {
            Self::DEFAULT_TEST_PAYLOAD
        } else {
            trimmed
        };
        let value: Value =
            serde_json::from_str(payload).context("Test internal event must be valid JSON")?;
        let obj = value
            .as_object()
            .context("Test internal event must be a JSON object")?;
        let event_type = obj
            .get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("stream.started")
            .to_owned();
        Ok(Self {
            event_type,
            external_id: "test-internal".to_owned(),
            payload: value,
        })
    }
}

#[derive(Debug, Clone)]
pub struct IncomingWebhook {
    pub platform: String,
    pub external_id: String,
    pub event_type: String,
    pub content_type: Option<String>,
    pub headers: HashMap<String, String>,
    pub body: String,
}

impl IncomingWebhook {
    pub fn from_event(platform: &str, event: &WebhookEvent) -> Self {
        let body = String::from_utf8_lossy(&event.body).into_owned();
        let parsed = serde_json::from_str::<Value>(&body).ok();
        let event_type = event
            .header("kick-event-type")
            .map(str::to_owned)
            .or_else(|| parsed.as_ref().and_then(extract_event_type))
            .unwrap_or_default();
        let external_id = event
            .header("kick-event-message-id")
            .map(str::to_owned)
            .or_else(|| parsed.as_ref().and_then(extract_event_id))
            .filter(|id| !id.trim().is_empty())
            .unwrap_or_else(|| hash_body(&event.body));
        Self {
            platform: platform.to_owned(),
            external_id,
            event_type,
            content_type: event.header("content-type").map(str::to_owned),
            headers: event.headers.clone(),
            body,
        }
    }

    pub fn from_test_payload(body: String) -> Self {
        let parsed = serde_json::from_str::<Value>(&body).ok();
        let event_type = parsed
            .as_ref()
            .and_then(extract_event_type)
            .unwrap_or_default();
        let content_type = parsed.is_some().then(|| "application/json".to_owned());
        Self {
            platform: "webhook".to_owned(),
            external_id: "test-webhook".to_owned(),
            event_type,
            content_type,
            headers: HashMap::new(),
            body,
        }
    }
}

fn extract_event_type(value: &Value) -> Option<String> {
    value
        .get("data")
        .and_then(|data| data.get("event_type"))
        .and_then(Value::as_str)
        .or_else(|| value.get("event_type").and_then(Value::as_str))
        .or_else(|| value.get("type").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn extract_event_id(value: &Value) -> Option<String> {
    value
        .get("data")
        .and_then(|data| data.get("event_uuid"))
        .and_then(Value::as_str)
        .or_else(|| value.get("event_uuid").and_then(Value::as_str))
        .or_else(|| value.get("id").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn hash_body(body: &[u8]) -> String {
    let digest = Sha256::digest(body);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

struct CompiledChatRule {
    id: u64,
    name: String,
    pattern: String,
    script: String,
    consume: bool,
    regex: regex::Regex,
    ast: Arc<rhai::AST>,
}

struct CompiledJmesRule {
    id: u64,
    name: String,
    pattern: String,
    script: String,
    expression: Arc<jmespath::Expression<'static>>,
    ast: Arc<rhai::AST>,
}

#[derive(Default)]
struct CompiledRuleSet {
    chat: Vec<Arc<CompiledChatRule>>,
    webhook: Vec<Arc<CompiledJmesRule>>,
    internal: Vec<Arc<CompiledJmesRule>>,
}

#[derive(Default)]
enum CompiledRulesCache {
    #[default]
    Cold,
    Warm {
        generation: u64,
        rules: Arc<CompiledRuleSet>,
    },
}

fn compile_rule_set(
    rows: Vec<StoredAutomation>,
    previous: Option<&CompiledRuleSet>,
) -> Result<(CompiledRuleSet, u64)> {
    let mut prev_chat: HashMap<u64, &Arc<CompiledChatRule>> = HashMap::new();
    let mut prev_webhook: HashMap<u64, &Arc<CompiledJmesRule>> = HashMap::new();
    let mut prev_internal: HashMap<u64, &Arc<CompiledJmesRule>> = HashMap::new();
    if let Some(prev) = previous {
        for rule in &prev.chat {
            prev_chat.insert(rule.id, rule);
        }
        for rule in &prev.webhook {
            prev_webhook.insert(rule.id, rule);
        }
        for rule in &prev.internal {
            prev_internal.insert(rule.id, rule);
        }
    }

    let mut compiled = CompiledRuleSet::default();
    let mut compiled_count = 0u64;

    for row in rows {
        let trigger = AutomationTrigger::parse(&row.trigger).unwrap_or_default();
        match trigger {
            AutomationTrigger::Chat => {
                if let Some(existing) = prev_chat.get(&row.id)
                    && existing.pattern == row.pattern
                    && existing.script == row.script
                {
                    if existing.name == row.name && existing.consume == row.consume {
                        compiled.chat.push(Arc::clone(existing));
                    } else {
                        compiled.chat.push(Arc::new(CompiledChatRule {
                            id: row.id,
                            name: row.name,
                            pattern: existing.pattern.clone(),
                            script: existing.script.clone(),
                            consume: row.consume,
                            regex: existing.regex.clone(),
                            ast: Arc::clone(&existing.ast),
                        }));
                    }
                    continue;
                }
                let regex = runtime::compile_chat_pattern(&row.pattern)?;
                let ast = Arc::new(runtime::compile_script(&row.script)?);
                compiled_count += 1;
                compiled.chat.push(Arc::new(CompiledChatRule {
                    id: row.id,
                    name: row.name,
                    pattern: row.pattern,
                    script: row.script,
                    consume: row.consume,
                    regex,
                    ast,
                }));
            }
            AutomationTrigger::Webhook => {
                if let Some(existing) = prev_webhook.get(&row.id)
                    && existing.pattern == row.pattern
                    && existing.script == row.script
                {
                    if existing.name == row.name {
                        compiled.webhook.push(Arc::clone(existing));
                    } else {
                        compiled.webhook.push(Arc::new(CompiledJmesRule {
                            id: row.id,
                            name: row.name,
                            pattern: existing.pattern.clone(),
                            script: existing.script.clone(),
                            expression: Arc::clone(&existing.expression),
                            ast: Arc::clone(&existing.ast),
                        }));
                    }
                    continue;
                }
                let expression = Arc::new(runtime::compile_jmespath(&row.pattern)?);
                let ast = Arc::new(runtime::compile_script(&row.script)?);
                compiled_count += 1;
                compiled.webhook.push(Arc::new(CompiledJmesRule {
                    id: row.id,
                    name: row.name,
                    pattern: row.pattern,
                    script: row.script,
                    expression,
                    ast,
                }));
            }
            AutomationTrigger::Internal => {
                if let Some(existing) = prev_internal.get(&row.id)
                    && existing.pattern == row.pattern
                    && existing.script == row.script
                {
                    if existing.name == row.name {
                        compiled.internal.push(Arc::clone(existing));
                    } else {
                        compiled.internal.push(Arc::new(CompiledJmesRule {
                            id: row.id,
                            name: row.name,
                            pattern: existing.pattern.clone(),
                            script: existing.script.clone(),
                            expression: Arc::clone(&existing.expression),
                            ast: Arc::clone(&existing.ast),
                        }));
                    }
                    continue;
                }
                let expression = Arc::new(runtime::compile_jmespath(&row.pattern)?);
                let ast = Arc::new(runtime::compile_script(&row.script)?);
                compiled_count += 1;
                compiled.internal.push(Arc::new(CompiledJmesRule {
                    id: row.id,
                    name: row.name,
                    pattern: row.pattern,
                    script: row.script,
                    expression,
                    ast,
                }));
            }
        }
    }

    Ok((compiled, compiled_count))
}

/// Owns live execution, outbound webhook delivery, and the shared alert schedule.
#[derive(Clone)]
pub struct AutomationEngine {
    db: toasty::Db,
    status: watch::Receiver<crate::server::preview::StreamStatus>,
    config: watch::Receiver<Arc<AppConfig>>,
    http_client: Client,
    queue: alerts::AlertQueue,
    cache: Arc<RwLock<CompiledRulesCache>>,
    reload_lock: Arc<tokio::sync::Mutex<()>>,
    compile_count: Arc<AtomicU64>,
}

impl AutomationEngine {
    pub fn new(
        db: toasty::Db,
        status: watch::Receiver<crate::server::preview::StreamStatus>,
        config: watch::Receiver<Arc<AppConfig>>,
        http_client: Client,
    ) -> Self {
        Self {
            db: db.clone(),
            status,
            config,
            http_client,
            queue: alerts::AlertQueue::new(db),
            cache: Arc::new(RwLock::new(CompiledRulesCache::default())),
            reload_lock: Arc::new(tokio::sync::Mutex::new(())),
            compile_count: Arc::new(AtomicU64::new(0)),
        }
    }

    #[cfg(test)]
    pub(crate) fn compile_count(&self) -> u64 {
        self.compile_count.load(Ordering::Acquire)
    }

    fn cached_rules_if_fresh(&self, generation: u64) -> Option<Arc<CompiledRuleSet>> {
        match &*self.cache.read() {
            CompiledRulesCache::Warm {
                generation: cached_gen,
                rules,
            } if *cached_gen == generation => Some(Arc::clone(rules)),
            _ => None,
        }
    }

    async fn compiled_rules(&self) -> Result<Arc<CompiledRuleSet>> {
        let current_gen = AUTOMATION_RULES_GENERATION.load(Ordering::Acquire);
        if let Some(rules) = self.cached_rules_if_fresh(current_gen) {
            return Ok(rules);
        }

        let _reload_guard = self.reload_lock.lock().await;
        let current_gen = AUTOMATION_RULES_GENERATION.load(Ordering::Acquire);
        if let Some(rules) = self.cached_rules_if_fresh(current_gen) {
            return Ok(rules);
        }

        let previous = match &*self.cache.read() {
            CompiledRulesCache::Warm { rules, .. } => Some(Arc::clone(rules)),
            CompiledRulesCache::Cold => None,
        };
        let mut db = self.db.clone();
        let rows = StoredAutomation::filter(StoredAutomation::fields().enabled().eq(true))
            .order_by(StoredAutomation::fields().id().asc())
            .exec(&mut db)
            .await?;

        let (compiled, newly_compiled) = tokio::task::spawn_blocking(move || {
            compile_rule_set(rows, previous.as_deref())
        })
        .await??;
        if newly_compiled > 0 {
            self.compile_count
                .fetch_add(newly_compiled, Ordering::Release);
        }

        let compiled = Arc::new(compiled);
        *self.cache.write() = CompiledRulesCache::Warm {
            generation: current_gen,
            rules: Arc::clone(&compiled),
        };
        Ok(compiled)
    }

    pub fn subscribe_alerts(&self) -> tokio::sync::broadcast::Receiver<alerts::Alert> {
        self.queue.subscribe()
    }

    fn current_variables(&self) -> runtime::ScriptVariables {
        let (vars, secrets) = self.config.borrow().split_event_variables();
        runtime::ScriptVariables { vars, secrets }
    }

    pub async fn test_draft(
        &self,
        trigger: AutomationTrigger,
        pattern: String,
        script: String,
        text: String,
        send_outbound: bool,
    ) -> Result<Option<DraftResult>> {
        let variables = self.current_variables();
        let variables_for_eval = variables.clone();
        let result = tokio::task::spawn_blocking(move || {
            let definition = AutomationDefinition {
                name: "Test".into(),
                trigger,
                pattern,
                script,
                enabled: false,
                consume: false,
            };
            match trigger {
                AutomationTrigger::Chat => {
                    let message = IncomingChatMessage {
                        source: crate::chat::Source::Twitch,
                        external_id: "test-message".into(),
                        author: "test_viewer".into(),
                        user_id: Some("test-viewer".into()),
                        text,
                        parts: vec![],
                        avatar_url: None,
                        sent_at: None,
                    };
                    runtime::test_message(&definition, &message, &variables_for_eval)
                }
                AutomationTrigger::Webhook => {
                    let webhook = IncomingWebhook::from_test_payload(text);
                    runtime::test_webhook(&definition, &webhook, &variables_for_eval)
                }
                AutomationTrigger::Internal => {
                    let event = InternalEvent::from_test_payload(text)?;
                    runtime::test_internal_event(&definition, &event, &variables_for_eval)
                }
            }
        })
        .await??;
        let Some(result) = result else {
            return Ok(None);
        };
        let preview = if result.alerts.is_empty() {
            None
        } else {
            Some(
                match alerts::validate_media(&self.db, &result.alerts).await {
                    Ok(()) => self.queue.enqueue(result.alerts.clone()).await,
                    Err(error) => Err(error),
                },
            )
        };
        let outbound_preview: Vec<runtime::OutboundRequest> = result
            .outbound
            .iter()
            .map(|req| req.redacted(&variables.secrets))
            .collect();
        let outbound_delivery = if send_outbound && !result.outbound.is_empty() {
            let mut results = Vec::with_capacity(result.outbound.len());
            for request in &result.outbound {
                let res = send_outbound_request(&self.http_client, request)
                    .await
                    .map_err(|error| {
                        runtime::scrub_secrets(&format!("{error:#}"), &variables.secrets)
                    });
                results.push(res);
            }
            Some(results)
        } else {
            None
        };
        Ok(Some(DraftResult {
            result,
            preview,
            outbound_preview,
            outbound_delivery,
        }))
    }

    pub async fn process_message(
        &self,
        message: &IncomingChatMessage,
    ) -> Result<Option<ProcessOutcome>> {
        if was_processed(&self.db, message).await? {
            return Ok(None);
        }
        if self.status.borrow().state != crate::server::preview::StreamState::Live {
            return Ok(Some(ProcessOutcome::empty()));
        }
        let rules = self.compiled_rules().await?;
        let variables = self.current_variables();
        let mut outcome = process_with_rules(&self.db, message, &variables, &rules.chat).await?;
        self.dispatch_side_effects(&mut outcome, variables.secrets)
            .await;
        Ok(Some(outcome))
    }

    pub async fn process_webhook(
        &self,
        webhook: &IncomingWebhook,
    ) -> Result<Option<ProcessOutcome>> {
        if was_webhook_processed(&self.db, webhook).await? {
            return Ok(None);
        }
        if self.status.borrow().state != crate::server::preview::StreamState::Live {
            return Ok(Some(ProcessOutcome::empty()));
        }
        let rules = self.compiled_rules().await?;
        let variables = self.current_variables();
        let mut outcome =
            process_webhook_with_rules(&self.db, webhook, &variables, &rules.webhook).await?;
        self.dispatch_side_effects(&mut outcome, variables.secrets)
            .await;
        Ok(Some(outcome))
    }

    pub async fn process_internal_event(
        &self,
        event: &InternalEvent,
    ) -> Result<Option<ProcessOutcome>> {
        if was_internal_event_processed(&self.db, event).await? {
            return Ok(None);
        }
        let rules = self.compiled_rules().await?;
        let variables = self.current_variables();
        let mut outcome =
            process_internal_event_with_rules(&self.db, event, &variables, &rules.internal).await?;
        self.dispatch_side_effects(&mut outcome, variables.secrets)
            .await;
        Ok(Some(outcome))
    }

    async fn dispatch_side_effects(
        &self,
        outcome: &mut ProcessOutcome,
        secrets: BTreeMap<String, String>,
    ) {
        if let Err(error) = self
            .queue
            .enqueue(std::mem::take(&mut outcome.alerts))
            .await
        {
            tracing::warn!("Could not queue committed automation alerts: {error:#}");
        }
        let pending = std::mem::take(&mut outcome.outbound);
        if !pending.is_empty() {
            let client = self.http_client.clone();
            let db = self.db.clone();
            tokio::spawn(async move {
                deliver_pending_outbound(db, client, pending, secrets).await;
            });
        }
    }
}

pub struct DraftResult {
    pub result: runtime::ScriptResult,
    pub preview: Option<Result<usize>>,
    pub outbound_preview: Vec<runtime::OutboundRequest>,
    pub outbound_delivery: Option<Vec<std::result::Result<(), String>>>,
}

#[derive(Debug, Clone)]
pub struct PendingOutbound {
    pub run_id: u64,
    pub requests: Vec<runtime::OutboundRequest>,
}

async fn send_outbound_request(client: &Client, request: &runtime::OutboundRequest) -> Result<()> {
    let url = request.url.clone();
    tokio::task::spawn_blocking(move || {
        crate::config::validate_outbound_url(&url, &["http", "https"], "Outbound webhook")
    })
    .await??;
    let mut builder = client
        .post(&request.url)
        .timeout(Duration::from_secs(10))
        .json(&request.body);
    for (name, value) in &request.headers {
        builder = builder.header(name, value);
    }
    let response = builder
        .send()
        .await
        .map_err(|error| error.without_url())
        .context("Outbound webhook request failed")?;
    anyhow::ensure!(
        response.status().is_success(),
        "Outbound webhook returned HTTP {}",
        response.status()
    );
    Ok(())
}

async fn deliver_pending_outbound(
    db: toasty::Db,
    client: Client,
    pending: Vec<PendingOutbound>,
    secrets: BTreeMap<String, String>,
) {
    for batch in pending {
        let mut errors = Vec::new();
        for request in &batch.requests {
            if let Err(error) = send_outbound_request(&client, request).await {
                let msg = runtime::scrub_secrets(&format!("{error:#}"), &secrets);
                tracing::warn!(run_id = batch.run_id, error = %msg, "Automation outbound webhook failed");
                errors.push(msg);
            }
        }
        if !errors.is_empty() {
            let combined: String = errors.join("; ").chars().take(4096).collect();
            let mut db = db.clone();
            if let Ok(Some(mut row)) = StoredRun::filter(StoredRun::fields().id().eq(batch.run_id))
                .first()
                .exec(&mut db)
                .await
            {
                let next_error = if row.error.is_empty() {
                    combined
                } else {
                    format!("{}; {combined}", row.error)
                        .chars()
                        .take(4096)
                        .collect()
                };
                let _ = row.update().error(next_error).exec(&mut db).await;
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutomationDefinition {
    pub name: String,
    #[serde(default)]
    pub trigger: AutomationTrigger,
    pub pattern: String,
    pub script: String,
    pub enabled: bool,
    pub consume: bool,
}

#[derive(Debug, toasty::Model)]
#[table = "chat_automations"]
struct StoredAutomation {
    #[key]
    #[auto]
    id: u64,
    name: String,
    trigger: String,
    pattern: String,
    script: String,
    enabled: bool,
    consume: bool,
}

#[derive(Debug, toasty::Model)]
#[table = "chat_automation_data"]
#[unique(name = "index_automation_data_scope", automation_id, scope)]
struct StoredData {
    #[key]
    #[auto]
    id: u64,
    automation_id: u64,
    scope: String,
    data: String,
}

#[derive(Debug, toasty::Model)]
#[table = "chat_automation_runs"]
#[unique(
    name = "index_automation_run_message",
    automation_id,
    source,
    external_id
)]
#[index(name = "index_automation_message", source, external_id)]
struct StoredRun {
    #[key]
    #[auto]
    id: u64,
    automation_id: u64,
    automation_name: String,
    source: String,
    external_id: String,
    author: String,
    output: String,
    error: String,
    received_at_unix_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Automation {
    pub id: u64,
    pub definition: AutomationDefinition,
}
impl From<StoredAutomation> for Automation {
    fn from(row: StoredAutomation) -> Self {
        Self {
            id: row.id,
            definition: AutomationDefinition {
                name: row.name,
                trigger: AutomationTrigger::parse(&row.trigger).unwrap_or_default(),
                pattern: row.pattern,
                script: row.script,
                enabled: row.enabled,
                consume: row.consume,
            },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Run {
    pub automation_name: String,
    pub author: String,
    pub source: String,
    pub output: String,
    pub error: String,
    pub received_at_unix_ms: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutomationSnapshot {
    pub automations: Vec<Automation>,
    pub recent: Vec<Run>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryScopeEntry {
    pub scope: String,
    pub data: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutomationMemoryGroup {
    pub automation_id: u64,
    pub automation_name: String,
    pub trigger: AutomationTrigger,
    pub entries: Vec<MemoryScopeEntry>,
}

pub async fn memory_snapshot(db: &toasty::Db) -> Result<Vec<AutomationMemoryGroup>> {
    let mut db = db.clone();
    let automations = StoredAutomation::all()
        .order_by(StoredAutomation::fields().id().asc())
        .exec(&mut db)
        .await?;
    let rows = StoredData::all().exec(&mut db).await?;
    let mut by_automation: HashMap<u64, Vec<MemoryScopeEntry>> = HashMap::new();
    for row in rows {
        let formatted = match serde_json::from_str::<Value>(&row.data) {
            Ok(Value::Object(map)) if map.is_empty() => continue,
            Ok(value) => serde_json::to_string_pretty(&value).unwrap_or(row.data),
            Err(_) => row.data,
        };
        by_automation
            .entry(row.automation_id)
            .or_default()
            .push(MemoryScopeEntry {
                scope: row.scope,
                data: formatted,
            });
    }
    let mut groups = Vec::new();
    for automation in automations {
        let Some(mut entries) = by_automation.remove(&automation.id) else {
            continue;
        };
        entries.sort_by(|a, b| match (a.scope == "global", b.scope == "global") {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => a.scope.cmp(&b.scope),
        });
        groups.push(AutomationMemoryGroup {
            automation_id: automation.id,
            automation_name: automation.name,
            trigger: AutomationTrigger::parse(&automation.trigger).unwrap_or_default(),
            entries,
        });
    }
    Ok(groups)
}

pub async fn snapshot(db: &toasty::Db) -> Result<AutomationSnapshot> {
    let mut db = db.clone();
    let automations = StoredAutomation::all()
        .order_by(StoredAutomation::fields().id().asc())
        .exec(&mut db)
        .await?
        .into_iter()
        .map(Automation::from)
        .collect();
    let recent = StoredRun::all()
        .order_by(StoredRun::fields().id().desc())
        .limit(20)
        .exec(&mut db)
        .await?
        .into_iter()
        .map(|row| Run {
            automation_name: row.automation_name,
            author: row.author,
            source: row.source,
            output: row.output,
            error: row.error,
            received_at_unix_ms: row.received_at_unix_ms,
        })
        .collect();
    Ok(AutomationSnapshot {
        automations,
        recent,
    })
}

pub async fn save(
    db: &toasty::Db,
    id: Option<u64>,
    definition: AutomationDefinition,
) -> Result<()> {
    let _ = save_with_memory_change(db, id, definition).await?;
    Ok(())
}

pub(crate) async fn save_with_memory_change(
    db: &toasty::Db,
    id: Option<u64>,
    mut definition: AutomationDefinition,
) -> Result<bool> {
    definition.name = definition.name.trim().to_string();
    if definition.trigger != AutomationTrigger::Chat {
        definition.consume = false;
    }
    // Validate on the blocking pool as scripts and regular expressions are compiled here.
    let validated = definition.clone();
    tokio::task::spawn_blocking(move || runtime::validate(&validated)).await??;
    let trigger = definition.trigger.as_str().to_owned();
    let mut db = db.clone();
    let memory_view_changed = if let Some(id) = id {
        let mut row = StoredAutomation::filter(StoredAutomation::fields().id().eq(id))
            .first()
            .exec(&mut db)
            .await?
            .context("Automation no longer exists")?;
        let metadata_changed = row.name != definition.name || row.trigger != trigger;
        row.update()
            .name(definition.name)
            .trigger(trigger)
            .pattern(definition.pattern)
            .script(definition.script)
            .enabled(definition.enabled)
            .consume(definition.consume)
            .exec(&mut db)
            .await?;
        metadata_changed && has_stored_memory(&mut db, id).await?
    } else {
        anyhow::ensure!(
            StoredAutomation::all().count().exec(&mut db).await? < 64,
            "At most 64 automations are supported"
        );
        toasty::create!(StoredAutomation {
            name: definition.name,
            trigger,
            pattern: definition.pattern,
            script: definition.script,
            enabled: definition.enabled,
            consume: definition.consume
        })
        .exec(&mut db)
        .await?;
        false
    };
    invalidate_compiled_rules();
    Ok(memory_view_changed)
}

pub async fn set_enabled(db: &toasty::Db, id: u64, enabled: bool) -> Result<()> {
    let mut db = db.clone();
    let mut row = StoredAutomation::filter(StoredAutomation::fields().id().eq(id))
        .first()
        .exec(&mut db)
        .await?
        .context("Automation no longer exists")?;
    row.update().enabled(enabled).exec(&mut db).await?;
    invalidate_compiled_rules();
    Ok(())
}

pub async fn export_all(db: &toasty::Db) -> Result<Vec<AutomationDefinition>> {
    let mut db = db.clone();
    let automations = StoredAutomation::all()
        .order_by(StoredAutomation::fields().id().asc())
        .exec(&mut db)
        .await?
        .into_iter()
        .map(|row| Automation::from(row).definition)
        .collect();
    Ok(automations)
}

pub async fn validate_definitions(
    mut definitions: Vec<AutomationDefinition>,
) -> Result<Vec<AutomationDefinition>> {
    anyhow::ensure!(
        definitions.len() <= 64,
        "At most 64 automations are supported"
    );
    for definition in &mut definitions {
        definition.name = definition.name.trim().to_string();
        if definition.trigger != AutomationTrigger::Chat {
            definition.consume = false;
        }
    }
    let validated = definitions.clone();
    tokio::task::spawn_blocking(move || {
        for definition in &validated {
            runtime::validate(definition)
                .with_context(|| format!("Invalid automation '{}'", definition.name))?;
        }
        Ok::<(), anyhow::Error>(())
    })
    .await??;
    Ok(definitions)
}

pub async fn replace_all_validated(
    db: &toasty::Db,
    definitions: Vec<AutomationDefinition>,
) -> Result<()> {
    let mut db = db.clone();
    let mut tx = db.transaction().await?;
    toasty::sql::statement("DELETE FROM chat_automations")
        .exec(&mut tx)
        .await?;
    toasty::sql::statement("DELETE FROM chat_automation_data")
        .exec(&mut tx)
        .await?;
    for definition in definitions {
        let trigger = definition.trigger.as_str().to_owned();
        toasty::create!(StoredAutomation {
            name: definition.name,
            trigger,
            pattern: definition.pattern,
            script: definition.script,
            enabled: definition.enabled,
            consume: definition.consume
        })
        .exec(&mut tx)
        .await?;
    }
    tx.commit().await?;
    invalidate_compiled_rules();
    Ok(())
}

pub async fn delete(db: &toasty::Db, id: u64) -> Result<()> {
    let _ = delete_with_memory_change(db, id).await?;
    Ok(())
}

pub(crate) async fn delete_with_memory_change(db: &toasty::Db, id: u64) -> Result<bool> {
    let mut db = db.clone();
    let mut tx = db.transaction().await?;
    let row = StoredAutomation::filter(StoredAutomation::fields().id().eq(id))
        .first()
        .exec(&mut tx)
        .await?
        .context("Automation no longer exists")?;
    let had_memory = has_stored_memory(&mut tx, id).await?;
    row.delete().exec(&mut tx).await?;
    toasty::sql::statement("DELETE FROM chat_automation_data WHERE automation_id = ?1")
        .bind(id)
        .exec(&mut tx)
        .await?;
    // Keep executions as an audit trail and delivery deduplication ledger.
    tx.commit().await?;
    invalidate_compiled_rules();
    Ok(had_memory)
}

async fn has_stored_memory(db: &mut dyn Executor, automation_id: u64) -> Result<bool> {
    Ok(
        StoredData::filter(StoredData::fields().automation_id().eq(automation_id))
            .first()
            .exec(db)
            .await?
            .is_some(),
    )
}

async fn load_data(
    db: &mut dyn Executor,
    automation_id: u64,
    scope: &str,
) -> Result<Map<String, Value>> {
    let row = StoredData::filter(
        StoredData::fields()
            .automation_id()
            .eq(automation_id)
            .and(StoredData::fields().scope().eq(scope)),
    )
    .first()
    .exec(db)
    .await?;
    Ok(match row {
        Some(row) => serde_json::from_str(&row.data)?,
        None => Map::new(),
    })
}

async fn save_data(
    db: &mut dyn Executor,
    automation_id: u64,
    scope: &str,
    data: Map<String, Value>,
) -> Result<bool> {
    let row = StoredData::filter(
        StoredData::fields()
            .automation_id()
            .eq(automation_id)
            .and(StoredData::fields().scope().eq(scope)),
    )
    .first()
    .exec(db)
    .await?;
    if let Some(mut row) = row {
        let next = serde_json::to_string(&data)?;
        if row.data == next {
            return Ok(false);
        }
        row.update().data(next).exec(db).await?;
        Ok(true)
    } else if !data.is_empty() {
        toasty::create!(StoredData {
            automation_id,
            scope: scope.to_owned(),
            data: serde_json::to_string(&data)?
        })
        .exec(db)
        .await?;
        Ok(true)
    } else {
        Ok(false)
    }
}

pub async fn was_processed(db: &toasty::Db, message: &IncomingChatMessage) -> Result<bool> {
    Ok(StoredRun::filter(
        StoredRun::fields()
            .source()
            .eq(message.source.as_str())
            .and(StoredRun::fields().external_id().eq(&message.external_id)),
    )
    .first()
    .exec(&mut db.clone())
    .await?
    .is_some())
}

pub async fn was_webhook_processed(db: &toasty::Db, webhook: &IncomingWebhook) -> Result<bool> {
    let source = webhook_run_source(&webhook.platform);
    Ok(StoredRun::filter(
        StoredRun::fields()
            .source()
            .eq(source)
            .and(StoredRun::fields().external_id().eq(&webhook.external_id)),
    )
    .first()
    .exec(&mut db.clone())
    .await?
    .is_some())
}

pub async fn was_internal_event_processed(db: &toasty::Db, event: &InternalEvent) -> Result<bool> {
    Ok(StoredRun::filter(
        StoredRun::fields()
            .source()
            .eq("internal")
            .and(StoredRun::fields().external_id().eq(&event.external_id)),
    )
    .first()
    .exec(&mut db.clone())
    .await?
    .is_some())
}

fn webhook_run_source(platform: &str) -> String {
    format!("webhook:{platform}")
}

pub struct ProcessOutcome {
    pub executed: bool,
    pub memory_changed: bool,
    pub succeeded: u64,
    pub failed: u64,
    pub consumed: bool,
    pub alerts: Vec<alerts::Alert>,
    pub outbound: Vec<PendingOutbound>,
}

impl ProcessOutcome {
    fn empty() -> Self {
        Self {
            executed: false,
            memory_changed: false,
            succeeded: 0,
            failed: 0,
            consumed: false,
            alerts: Vec::new(),
            outbound: Vec::new(),
        }
    }
}

async fn load_compiled_rules_for_trigger(
    db: &toasty::Db,
    trigger: AutomationTrigger,
) -> Result<CompiledRuleSet> {
    let mut db = db.clone();
    let rows = StoredAutomation::filter(
        StoredAutomation::fields()
            .enabled()
            .eq(true)
            .and(StoredAutomation::fields().trigger().eq(trigger.as_str())),
    )
    .order_by(StoredAutomation::fields().id().asc())
    .exec(&mut db)
    .await?;
    let (compiled, _) = tokio::task::spawn_blocking(move || compile_rule_set(rows, None)).await??;
    Ok(compiled)
}

/// The actor calls this only while Live. All matching scripts run in ID order.
/// Successful state changes and all execution records commit together.
pub async fn process(
    db: &toasty::Db,
    message: &IncomingChatMessage,
    variables: &runtime::ScriptVariables,
) -> Result<ProcessOutcome> {
    let rules = load_compiled_rules_for_trigger(db, AutomationTrigger::Chat).await?;
    process_with_rules(db, message, variables, &rules.chat).await
}

async fn process_with_rules(
    db: &toasty::Db,
    message: &IncomingChatMessage,
    variables: &runtime::ScriptVariables,
    rules: &[Arc<CompiledChatRule>],
) -> Result<ProcessOutcome> {
    if rules.is_empty() {
        return Ok(ProcessOutcome::empty());
    }
    let mut matched_rules = Vec::new();
    for rule in rules {
        let Some(captures) = rule.regex.captures(&message.text) else {
            continue;
        };
        let captures: Vec<String> = captures
            .iter()
            .map(|m| m.map(|m| m.as_str()).unwrap_or("").to_owned())
            .collect();
        matched_rules.push((rule, captures));
    }
    if matched_rules.is_empty() {
        return Ok(ProcessOutcome::empty());
    }

    let media_db = db.clone();
    let mut db = db.clone();
    let mut tx = db.transaction().await?;
    let mut outcome = ProcessOutcome::empty();
    let viewer_key = message
        .user_id
        .as_ref()
        .map(|id| format!("{}:{id}", message.source));

    for (rule, captures) in matched_rules {
        let state = load_data(&mut tx, rule.id, "global").await?;
        let viewer = match &viewer_key {
            Some(key) => load_data(&mut tx, rule.id, key).await?,
            None => Map::new(),
        };
        let ast = Arc::clone(&rule.ast);
        let incoming = message.clone();
        let variables_clone = variables.clone();
        let now = now_unix_ms();
        let result = tokio::task::spawn_blocking(move || {
            runtime::evaluate_ast(
                &ast,
                &incoming,
                captures,
                state,
                viewer,
                &variables_clone,
                now,
            )
        })
        .await?;
        let result = match result {
            Ok(result) => alerts::validate_media(&media_db, &result.alerts)
                .await
                .map(|()| result),
            Err(error) => Err(error),
        };
        let (output, error, outbound) = match result {
            Ok(result) => {
                outcome.memory_changed |=
                    save_data(&mut tx, rule.id, "global", result.state).await?;
                if let Some(key) = &viewer_key {
                    outcome.memory_changed |=
                        save_data(&mut tx, rule.id, key, result.viewer).await?;
                }
                outcome.alerts.extend(result.alerts);
                outcome.consumed |= rule.consume;
                (result.output, String::new(), result.outbound)
            }
            Err(error) => (
                String::new(),
                runtime::scrub_secrets(&error.to_string(), &variables.secrets)
                    .chars()
                    .take(4096)
                    .collect(),
                Vec::new(),
            ),
        };
        if error.is_empty() {
            outcome.succeeded += 1;
        } else {
            outcome.failed += 1;
        }
        let stored_run = toasty::create!(StoredRun {
            automation_id: rule.id,
            automation_name: rule.name.clone(),
            source: message.source.to_string(),
            external_id: message.external_id.clone(),
            author: message.author.clone(),
            output,
            error,
            received_at_unix_ms: now,
        })
        .exec(&mut tx)
        .await?;
        if !outbound.is_empty() {
            outcome.outbound.push(PendingOutbound {
                run_id: stored_run.id,
                requests: outbound,
            });
        }
        outcome.executed = true;
    }
    tx.commit().await?;
    Ok(outcome)
}

/// Runs all matching enabled webhook automations in ID order.
/// Successful state changes and all execution records commit together.
pub async fn process_webhook(
    db: &toasty::Db,
    webhook: &IncomingWebhook,
    variables: &runtime::ScriptVariables,
) -> Result<ProcessOutcome> {
    let rules = load_compiled_rules_for_trigger(db, AutomationTrigger::Webhook).await?;
    process_webhook_with_rules(db, webhook, variables, &rules.webhook).await
}

async fn process_webhook_with_rules(
    db: &toasty::Db,
    webhook: &IncomingWebhook,
    variables: &runtime::ScriptVariables,
    rules: &[Arc<CompiledJmesRule>],
) -> Result<ProcessOutcome> {
    if rules.is_empty() {
        return Ok(ProcessOutcome::empty());
    }
    let webhook_data = runtime::webhook_value(webhook);
    let mut matched_rules = Vec::new();
    for rule in rules {
        let Some(matched) = runtime::eval_jmespath(&rule.expression, &webhook_data)? else {
            continue;
        };
        matched_rules.push((rule, matched));
    }
    if matched_rules.is_empty() {
        return Ok(ProcessOutcome::empty());
    }

    let media_db = db.clone();
    let mut db = db.clone();
    let mut tx = db.transaction().await?;
    let mut outcome = ProcessOutcome::empty();
    let run_source = webhook_run_source(&webhook.platform);
    let run_author = if webhook.event_type.is_empty() {
        "webhook".to_owned()
    } else {
        webhook.event_type.clone()
    };

    for (rule, matched) in matched_rules {
        let state = load_data(&mut tx, rule.id, "global").await?;
        let ast = Arc::clone(&rule.ast);
        let webhook_value = webhook_data.clone();
        let variables_clone = variables.clone();
        let now = now_unix_ms();
        let result = tokio::task::spawn_blocking(move || {
            runtime::evaluate_webhook_ast(
                &ast,
                webhook_value,
                matched,
                state,
                &variables_clone,
                now,
            )
        })
        .await?;
        let result = match result {
            Ok(result) => alerts::validate_media(&media_db, &result.alerts)
                .await
                .map(|()| result),
            Err(error) => Err(error),
        };
        let (output, error, outbound) = match result {
            Ok(result) => {
                outcome.memory_changed |=
                    save_data(&mut tx, rule.id, "global", result.state).await?;
                outcome.alerts.extend(result.alerts);
                (result.output, String::new(), result.outbound)
            }
            Err(error) => (
                String::new(),
                runtime::scrub_secrets(&error.to_string(), &variables.secrets)
                    .chars()
                    .take(4096)
                    .collect(),
                Vec::new(),
            ),
        };
        if error.is_empty() {
            outcome.succeeded += 1;
        } else {
            outcome.failed += 1;
        }
        let stored_run = toasty::create!(StoredRun {
            automation_id: rule.id,
            automation_name: rule.name.clone(),
            source: run_source.clone(),
            external_id: webhook.external_id.clone(),
            author: run_author.clone(),
            output,
            error,
            received_at_unix_ms: now,
        })
        .exec(&mut tx)
        .await?;
        if !outbound.is_empty() {
            outcome.outbound.push(PendingOutbound {
                run_id: stored_run.id,
                requests: outbound,
            });
        }
        outcome.executed = true;
    }
    tx.commit().await?;
    Ok(outcome)
}

/// Runs all matching enabled internal-event automations in ID order (regardless of live state).
pub async fn process_internal_event(
    db: &toasty::Db,
    event: &InternalEvent,
    variables: &runtime::ScriptVariables,
) -> Result<ProcessOutcome> {
    let rules = load_compiled_rules_for_trigger(db, AutomationTrigger::Internal).await?;
    process_internal_event_with_rules(db, event, variables, &rules.internal).await
}

async fn process_internal_event_with_rules(
    db: &toasty::Db,
    event: &InternalEvent,
    variables: &runtime::ScriptVariables,
    rules: &[Arc<CompiledJmesRule>],
) -> Result<ProcessOutcome> {
    if rules.is_empty() {
        return Ok(ProcessOutcome::empty());
    }
    let event_data = runtime::internal_event_value(event);
    let mut matched_rules = Vec::new();
    for rule in rules {
        let Some(matched) = runtime::eval_jmespath(&rule.expression, &event_data)? else {
            continue;
        };
        matched_rules.push((rule, matched));
    }
    if matched_rules.is_empty() {
        return Ok(ProcessOutcome::empty());
    }

    let media_db = db.clone();
    let mut db = db.clone();
    let mut tx = db.transaction().await?;
    let mut outcome = ProcessOutcome::empty();

    for (rule, matched) in matched_rules {
        let state = load_data(&mut tx, rule.id, "global").await?;
        let ast = Arc::clone(&rule.ast);
        let event_value = event_data.clone();
        let variables_clone = variables.clone();
        let now = now_unix_ms();
        let result = tokio::task::spawn_blocking(move || {
            runtime::evaluate_internal_ast(&ast, event_value, matched, state, &variables_clone, now)
        })
        .await?;
        let result = match result {
            Ok(result) => alerts::validate_media(&media_db, &result.alerts)
                .await
                .map(|()| result),
            Err(error) => Err(error),
        };
        let (output, error, outbound) = match result {
            Ok(result) => {
                outcome.memory_changed |=
                    save_data(&mut tx, rule.id, "global", result.state).await?;
                outcome.alerts.extend(result.alerts);
                (result.output, String::new(), result.outbound)
            }
            Err(error) => (
                String::new(),
                runtime::scrub_secrets(&error.to_string(), &variables.secrets)
                    .chars()
                    .take(4096)
                    .collect(),
                Vec::new(),
            ),
        };
        if error.is_empty() {
            outcome.succeeded += 1;
        } else {
            outcome.failed += 1;
        }
        let stored_run = toasty::create!(StoredRun {
            automation_id: rule.id,
            automation_name: rule.name.clone(),
            source: "internal".to_owned(),
            external_id: event.external_id.clone(),
            author: event.event_type.clone(),
            output,
            error,
            received_at_unix_ms: now,
        })
        .exec(&mut tx)
        .await?;
        if !outbound.is_empty() {
            outcome.outbound.push(PendingOutbound {
                run_id: stored_run.id,
                requests: outbound,
            });
        }
        outcome.executed = true;
    }
    tx.commit().await?;
    Ok(outcome)
}

#[cfg(test)]
mod tests;
