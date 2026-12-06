//! Bounded synchronous script evaluation, with no filesystem, networking or database access.
use super::{
    AutomationDefinition, AutomationTrigger, IncomingWebhook, InternalEvent, alerts::Alert,
};
use crate::chat::IncomingChatMessage;
use anyhow::{Result, anyhow};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use parking_lot::Mutex;
use rhai::{AST, Dynamic, Engine, EvalAltResult, Scope};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

pub const MAX_OUTBOUND_REQUESTS: usize = 8;
const MAX_OUTBOUND_BODY_BYTES: usize = 64 * 1024;
const MAX_OUTBOUND_HEADERS: usize = 16;

#[derive(Debug, Clone, Default)]
pub struct ScriptVariables {
    pub vars: BTreeMap<String, String>,
    pub secrets: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboundKind {
    Discord,
    Webhook,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutboundRequest {
    pub kind: OutboundKind,
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    pub body: Value,
}

impl OutboundRequest {
    pub fn redacted(&self, secrets: &BTreeMap<String, String>) -> Self {
        let mut headers = BTreeMap::new();
        for (k, v) in &self.headers {
            let safe = if is_sensitive_header(k) {
                "[redacted]".to_owned()
            } else {
                scrub_secrets(v, secrets)
            };
            headers.insert(k.clone(), safe);
        }
        Self {
            kind: self.kind,
            url: scrub_secrets(&self.url, secrets),
            headers,
            body: scrub_json_secrets(&self.body, secrets),
        }
    }
}

fn is_sensitive_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "authorization" | "proxy-authorization" | "cookie" | "x-api-key"
    )
}

fn is_forbidden_outbound_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "host" | "content-length" | "transfer-encoding" | "connection" | "upgrade"
    )
}

pub fn scrub_secrets(input: &str, secrets: &BTreeMap<String, String>) -> String {
    let mut out = input.to_owned();
    for value in secrets.values() {
        if value.len() >= 4 && out.contains(value.as_str()) {
            out = out.replace(value.as_str(), "[redacted]");
        }
    }
    out
}

fn scrub_json_secrets(value: &Value, secrets: &BTreeMap<String, String>) -> Value {
    match value {
        Value::String(s) => Value::String(scrub_secrets(s, secrets)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| scrub_json_secrets(item, secrets))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), scrub_json_secrets(v, secrets)))
                .collect(),
        ),
        other => other.clone(),
    }
}

#[derive(Clone)]
struct Overlay(Arc<Mutex<Vec<Alert>>>);

#[derive(Clone)]
struct DiscordApi(Arc<Mutex<Vec<OutboundRequest>>>);

#[derive(Clone)]
struct WebhookApi(Arc<Mutex<Vec<OutboundRequest>>>);

fn push_outbound(
    queue: &Arc<Mutex<Vec<OutboundRequest>>>,
    kind: OutboundKind,
    url: String,
    headers: BTreeMap<String, String>,
    body: Value,
) -> Result<(), Box<EvalAltResult>> {
    let trimmed = url.trim().to_owned();
    if trimmed.is_empty() {
        return Err("Outbound URL cannot be empty".into());
    }
    let parsed = reqwest::Url::parse(&trimmed)
        .map_err(|e| Box::<EvalAltResult>::from(format!("Invalid outbound URL: {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("Outbound URL must use http or https".into());
    }
    let body_bytes = serde_json::to_vec(&body)
        .map_err(|e| Box::<EvalAltResult>::from(format!("Invalid JSON body: {e}")))?;
    if body_bytes.len() > MAX_OUTBOUND_BODY_BYTES {
        return Err("Outbound request body exceeds 64 KiB".into());
    }
    let mut requests = queue.lock();
    if requests.len() >= MAX_OUTBOUND_REQUESTS {
        return Err(
            format!("At most {MAX_OUTBOUND_REQUESTS} outbound requests per execution").into(),
        );
    }
    requests.push(OutboundRequest {
        kind,
        url: trimmed,
        headers,
        body,
    });
    Ok(())
}

fn parse_headers(map: rhai::Map) -> Result<BTreeMap<String, String>, Box<EvalAltResult>> {
    if map.len() > MAX_OUTBOUND_HEADERS {
        return Err(format!("At most {MAX_OUTBOUND_HEADERS} outbound headers are allowed").into());
    }
    let mut headers = BTreeMap::new();
    for (key, value) in map {
        let name = key.trim().to_owned();
        if name.is_empty() || is_forbidden_outbound_header(&name) {
            return Err(format!("Header '{name}' is not allowed").into());
        }
        let val = value
            .into_string()
            .map_err(|_| Box::<EvalAltResult>::from(format!("Header '{name}' must be a string")))?;
        headers.insert(name, val);
    }
    Ok(headers)
}

pub const EXAMPLE_SCRIPT: &str = r#"// This script runs when the message matches your pattern.
// Example pattern: (?i)^!roll(?:\s+(\w+))?$
// captures[0] is the full match; later entries are capture groups.
let matched = captures[0];
let argument = if captures.len() > 1 { captures[1] } else { "" };

// Message fields: platform, id, author, user_id and text.
// user_id is empty when the platform did not provide an account ID.
let author = message.author;
let platform = message.platform;
let message_id = message.id;
let text = message.text;

// state is shared by this automation and persists between executions.
let total = if state.contains("total") { state.total } else { 0 };
state.total = total + 1;
state.last_run_ms = now_ms; // Current Unix time in milliseconds.

// viewer persists separately for each platform account. Only write it
// when a user ID is available.
let visits = 0;
if message.user_id != "" {
    visits = if viewer.contains("visits") { viewer.visits } else { 0 };
    visits += 1;
    viewer.visits = visits;
}

let roll = random_int(100); // A random integer from 1 through 100.
let result = author + " rolled " + roll.to_string();

// Alerts appear on the OBS alert overlay. At least one of text, image or
// video or sound is required; duration_ms must be between 250 and 60000.
overlay.show(#{
    text: result,
    // image: "your-uploaded-image.gif", // Uncomment after uploading it.
    // sound: "your-uploaded-sound.mp3", // Uncomment after uploading it.
    position: #{x: 0, y: 0, width: 50, height: 60}, // Percent of OBS canvas.
    duration_ms: 8000
});

// The final string appears in Recent executions (it is not sent to chat).
// Return () instead to leave the output empty.
result
"#;

pub const EXAMPLE_WEBHOOK_SCRIPT: &str = r#"// This script runs when the JMESPath expression evaluates to a truthy value.
// Example expressions:
//   event_type == 'channel.followed'
//   platform == 'kick' && payload.follower.username
//   `true`  (match every webhook)
//
// `matched` holds the result of the JMESPath expression.
// `webhook` fields: platform, id, event_type, content_type, headers, body and payload.
// `payload` is the parsed JSON value when body is valid JSON, or () otherwise.
let platform = webhook.platform;
let event_type = webhook.event_type;

// state is shared by this automation and persists between executions.
let total = if state.contains("total") { state.total } else { 0 };
state.total = total + 1;
state.last_run_ms = now_ms;

let label = if event_type != "" { event_type } else { platform };
let result = "Webhook " + label + " (#" + state.total.to_string() + ")";

// Alerts appear on the OBS alert overlay.
overlay.show(#{
    text: result,
    position: #{x: 0, y: 0, width: 50, height: 60},
    duration_ms: 5000
});

result
"#;

pub const EXAMPLE_INTERNAL_SCRIPT: &str = r#"// Isolated example: post to Discord when the stream goes live.
// Expression: type == 'stream.started'
// Add a secret variable named `discord_webhook` via the Variables button first.
if !secret.contains("discord_webhook") {
    throw "Configure a secret variable named 'discord_webhook' first";
}

let links = "";
for target in event.targets {
    if target.public_url != () && target.public_url != "" {
        if links != "" { links += "\n"; }
        links += "[" + target.name + "](" + target.public_url + ")";
    }
}

let payload = #{ content: "Stream is live!" };
if links != "" {
    payload.embeds = [#{ title: "Watch live", description: links }];
}

discord.send(secret.discord_webhook, payload);
"Queued Discord live announcement"
"#;

pub const GIVEAWAY_SCRIPT: &str = r#"// One attempt per platform account. Change these rules however you like.
if message.user_id == "" { throw "A platform user ID is required"; }
let attempts = if viewer.contains("attempts") { viewer.attempts } else { 0 };
if attempts > 0 { return message.author + ": already rolled"; }
viewer.attempts = attempts + 1;
let rolled = random_int(10000); // Uniform integer from 1 through 10,000.
viewer.last_roll = rolled;
if rolled == 1 {
    viewer.winner = true;
    message.author + " WON!"
} else {
    message.author + " rolled " + rolled.to_string()
}"#;

pub const POINTS_SCRIPT: &str = r#"if message.user_id == "" { throw "A platform user ID is required"; }
let points = if viewer.contains("points") { viewer.points } else { 0 };
viewer.points = points + 1;
message.author + " has " + viewer.points.to_string() + " points"
"#;

fn shared_engine() -> &'static Engine {
    static ENGINE: OnceLock<Engine> = OnceLock::new();
    ENGINE.get_or_init(build_engine)
}

fn build_engine() -> Engine {
    let mut engine = Engine::new();
    engine
        .set_max_operations(20_000)
        .set_max_call_levels(16)
        .set_max_expr_depths(32, 16)
        .set_max_variables(64)
        .set_max_functions(16)
        .set_max_string_size(8192)
        .set_max_array_size(256)
        .set_max_map_size(256);
    engine.register_type_with_name::<Overlay>("Overlay");
    engine.register_type_with_name::<DiscordApi>("Discord");
    engine.register_type_with_name::<WebhookApi>("Webhook");
    engine.register_fn(
        "show",
        |overlay: &mut Overlay, options: rhai::Map| -> Result<(), Box<EvalAltResult>> {
            let alert: Alert = rhai::serde::from_dynamic(&Dynamic::from_map(options))
                .map_err(|e| Box::<EvalAltResult>::from(e.to_string()))?;
            alert
                .validate()
                .map_err(|e| Box::<EvalAltResult>::from(e.to_string()))?;
            let mut alerts = overlay.0.lock();
            if alerts.len() >= 8 {
                return Err("At most 8 alerts per execution".into());
            }
            alerts.push(alert);
            Ok(())
        },
    );
    engine.register_fn(
        "send",
        |discord: &mut DiscordApi, url: &str, content: &str| -> Result<(), Box<EvalAltResult>> {
            let content: String = content.chars().take(2000).collect();
            if content.trim().is_empty() {
                return Err("Discord message content cannot be empty".into());
            }
            let body = serde_json::json!({
                "content": content,
                "allowed_mentions": { "parse": [] },
            });
            push_outbound(
                &discord.0,
                OutboundKind::Discord,
                url.to_owned(),
                BTreeMap::new(),
                body,
            )
        },
    );
    engine.register_fn(
        "send",
        |discord: &mut DiscordApi,
         url: &str,
         payload: rhai::Map|
         -> Result<(), Box<EvalAltResult>> {
            let mut body: Map<String, Value> =
                rhai::serde::from_dynamic(&Dynamic::from_map(payload))
                    .map_err(|e| Box::<EvalAltResult>::from(e.to_string()))?;
            if !body.contains_key("allowed_mentions") {
                body.insert(
                    "allowed_mentions".into(),
                    serde_json::json!({ "parse": [] }),
                );
            }
            if let Some(Value::String(content)) = body.get_mut("content") {
                *content = content.chars().take(2000).collect();
            }
            push_outbound(
                &discord.0,
                OutboundKind::Discord,
                url.to_owned(),
                BTreeMap::new(),
                Value::Object(body),
            )
        },
    );
    engine.register_fn(
        "post",
        |webhook: &mut WebhookApi, url: &str, body: Dynamic| -> Result<(), Box<EvalAltResult>> {
            let json_body: Value = rhai::serde::from_dynamic(&body)
                .map_err(|e| Box::<EvalAltResult>::from(e.to_string()))?;
            push_outbound(
                &webhook.0,
                OutboundKind::Webhook,
                url.to_owned(),
                BTreeMap::new(),
                json_body,
            )
        },
    );
    engine.register_fn(
        "post",
        |webhook: &mut WebhookApi,
         url: &str,
         body: Dynamic,
         headers: rhai::Map|
         -> Result<(), Box<EvalAltResult>> {
            let json_body: Value = rhai::serde::from_dynamic(&body)
                .map_err(|e| Box::<EvalAltResult>::from(e.to_string()))?;
            let headers = parse_headers(headers)?;
            push_outbound(
                &webhook.0,
                OutboundKind::Webhook,
                url.to_owned(),
                headers,
                json_body,
            )
        },
    );
    engine.on_print(|_| {});
    engine.on_debug(|_, _, _| {});
    engine.register_fn(
        "random_int",
        |upper: i64| -> Result<i64, Box<EvalAltResult>> {
            if upper < 1 {
                return Err("random_int requires a positive upper bound".into());
            }
            let sides = upper as u64;
            let threshold = sides.wrapping_neg() % sides;
            loop {
                let mut bytes = [0; 8];
                SystemRandom::new()
                    .fill(&mut bytes)
                    .map_err(|_| Box::<EvalAltResult>::from("Random generator failed"))?;
                let value = u64::from_le_bytes(bytes);
                if value >= threshold {
                    return Ok((value % sides + 1) as i64);
                }
            }
        },
    );
    engine
}

pub fn compile_chat_pattern(pattern: &str) -> Result<regex::Regex> {
    regex::Regex::new(pattern).map_err(|e| anyhow!("Invalid pattern: {e}"))
}

pub fn compile_jmespath(expression: &str) -> Result<jmespath::Expression<'static>> {
    jmespath::compile(expression).map_err(|e| anyhow!("Invalid JMESPath expression: {e}"))
}

pub fn compile_script(script: &str) -> Result<AST> {
    shared_engine()
        .compile(script)
        .map_err(|e| anyhow!("Invalid script: {e}"))
}

pub fn eval_jmespath(
    compiled: &jmespath::Expression<'static>,
    data: &Value,
) -> Result<Option<Value>> {
    let result = compiled
        .search(data)
        .map_err(|e| anyhow!("JMESPath evaluation failed: {e}"))?;
    if !result.is_truthy() {
        return Ok(None);
    }
    Ok(Some(serde_json::to_value(result.as_ref())?))
}

pub fn validate(definition: &AutomationDefinition) -> Result<()> {
    anyhow::ensure!(
        !definition.name.trim().is_empty() && definition.name.chars().count() <= 80,
        "Name must be 1–80 characters"
    );
    anyhow::ensure!(
        !definition.pattern.is_empty() && definition.pattern.len() <= 1024,
        "Pattern must be 1–1,024 bytes"
    );
    match definition.trigger {
        AutomationTrigger::Chat => {
            compile_chat_pattern(&definition.pattern)?;
        }
        AutomationTrigger::Webhook | AutomationTrigger::Internal => {
            compile_jmespath(&definition.pattern)?;
        }
    }
    anyhow::ensure!(
        !definition.script.trim().is_empty() && definition.script.len() <= 16_384,
        "Script must be 1–16,384 bytes"
    );
    compile_script(&definition.script)?;
    Ok(())
}

pub struct ScriptResult {
    pub state: Map<String, Value>,
    pub viewer: Map<String, Value>,
    pub output: String,
    pub alerts: Vec<Alert>,
    pub outbound: Vec<OutboundRequest>,
}

/// Runs an editor draft with fresh state and no persistent side effects.
pub fn test_message(
    definition: &AutomationDefinition,
    message: &IncomingChatMessage,
    variables: &ScriptVariables,
) -> Result<Option<ScriptResult>> {
    validate(definition)?;
    anyhow::ensure!(
        !message.text.is_empty() && message.text.len() <= 5000,
        "Test message must be 1–5,000 bytes"
    );
    let regex = regex::Regex::new(&definition.pattern)?;
    let Some(captures) = regex.captures(&message.text) else {
        return Ok(None);
    };
    let captures = captures
        .iter()
        .map(|m| m.map(|m| m.as_str()).unwrap_or("").to_owned())
        .collect();
    evaluate(
        &definition.script,
        message,
        captures,
        Map::new(),
        Map::new(),
        variables,
        crate::util::now_unix_ms(),
    )
    .map(Some)
}

fn dynamic<T: serde::Serialize>(value: T) -> Result<Dynamic> {
    rhai::serde::to_dynamic(value).map_err(|e| anyhow!(e.to_string()))
}

fn read_map(scope: &Scope<'_>, name: &str) -> Result<Map<String, Value>> {
    let value = scope
        .get_value::<Dynamic>(name)
        .ok_or_else(|| anyhow!("Missing {name} data"))?;
    let map: Map<String, Value> = rhai::serde::from_dynamic(&value)
        .map_err(|e| anyhow!("{name} must remain a JSON object: {e}"))?;
    anyhow::ensure!(
        serde_json::to_vec(&map)?.len() <= 65_536,
        "{name} data exceeds 64 KiB"
    );
    Ok(map)
}

pub fn webhook_value(webhook: &IncomingWebhook) -> Value {
    let payload: Value = serde_json::from_str(&webhook.body).unwrap_or(Value::Null);
    serde_json::json!({
        "platform": webhook.platform,
        "id": webhook.external_id,
        "event_type": webhook.event_type,
        "content_type": webhook.content_type.as_deref().unwrap_or(""),
        "headers": webhook.headers,
        "body": webhook.body,
        "payload": payload,
    })
}

pub fn match_webhook(expression: &str, webhook: &IncomingWebhook) -> Result<Option<Value>> {
    let compiled = compile_jmespath(expression)?;
    let data = webhook_value(webhook);
    eval_jmespath(&compiled, &data)
}

/// Runs an editor webhook draft with fresh state and no persistent side effects.
pub fn test_webhook(
    definition: &AutomationDefinition,
    webhook: &IncomingWebhook,
    variables: &ScriptVariables,
) -> Result<Option<ScriptResult>> {
    validate(definition)?;
    anyhow::ensure!(
        !webhook.body.is_empty() && webhook.body.len() <= 128 * 1024,
        "Test webhook payload must be 1–131,072 bytes"
    );
    let Some(matched) = match_webhook(&definition.pattern, webhook)? else {
        return Ok(None);
    };
    evaluate_webhook(
        &definition.script,
        webhook,
        matched,
        Map::new(),
        variables,
        crate::util::now_unix_ms(),
    )
    .map(Some)
}

pub fn internal_event_value(event: &InternalEvent) -> Value {
    let mut map = match &event.payload {
        Value::Object(obj) => obj.clone(),
        _ => Map::new(),
    };
    map.insert("type".into(), Value::String(event.event_type.clone()));
    map.insert("id".into(), Value::String(event.external_id.clone()));
    Value::Object(map)
}

pub fn match_internal_event(expression: &str, event: &InternalEvent) -> Result<Option<Value>> {
    let compiled = compile_jmespath(expression)?;
    let data = internal_event_value(event);
    eval_jmespath(&compiled, &data)
}

/// Runs an editor internal-event draft with fresh state and no persistent side effects.
pub fn test_internal_event(
    definition: &AutomationDefinition,
    event: &InternalEvent,
    variables: &ScriptVariables,
) -> Result<Option<ScriptResult>> {
    validate(definition)?;
    let Some(matched) = match_internal_event(&definition.pattern, event)? else {
        return Ok(None);
    };
    evaluate_internal(
        &definition.script,
        event,
        matched,
        Map::new(),
        variables,
        crate::util::now_unix_ms(),
    )
    .map(Some)
}

pub fn evaluate_internal(
    script: &str,
    event: &InternalEvent,
    matched: Value,
    state: Map<String, Value>,
    variables: &ScriptVariables,
    now_ms: u64,
) -> Result<ScriptResult> {
    let ast = compile_script(script)?;
    evaluate_internal_ast(
        &ast,
        internal_event_value(event),
        matched,
        state,
        variables,
        now_ms,
    )
}

pub fn evaluate_internal_ast(
    ast: &AST,
    event_value: Value,
    matched: Value,
    state: Map<String, Value>,
    variables: &ScriptVariables,
    now_ms: u64,
) -> Result<ScriptResult> {
    let engine = shared_engine();
    let mut scope = Scope::new();
    let overlay = Overlay(Arc::new(Mutex::new(Vec::new())));
    let outbound = Arc::new(Mutex::new(Vec::new()));
    scope.push("overlay", overlay.clone());
    scope.push("discord", DiscordApi(Arc::clone(&outbound)));
    scope.push("http", WebhookApi(Arc::clone(&outbound)));
    scope.push_constant_dynamic("vars", dynamic(&variables.vars)?);
    scope.push_constant_dynamic("secret", dynamic(&variables.secrets)?);
    scope.push_constant_dynamic("event", dynamic(event_value)?);
    scope.push_constant_dynamic("matched", dynamic(matched)?);
    scope.push_constant("now_ms", i64::try_from(now_ms)?);
    scope.push_dynamic("state", dynamic(state)?);
    let result: Dynamic = engine
        .eval_ast_with_scope(&mut scope, ast)
        .map_err(|e| anyhow!(scrub_secrets(&e.to_string(), &variables.secrets)))?;
    let output = if result.is_unit() {
        String::new()
    } else {
        result
            .try_cast::<String>()
            .ok_or_else(|| anyhow!("Script must return a string or ()"))?
    };
    let output = scrub_secrets(&output, &variables.secrets);
    anyhow::ensure!(output.len() <= 4096, "Script output exceeds 4 KiB");
    let state = read_map(&scope, "state")?;
    Ok(ScriptResult {
        state,
        viewer: Map::new(),
        output,
        alerts: overlay.0.lock().clone(),
        outbound: outbound.lock().clone(),
    })
}

pub fn evaluate_webhook(
    script: &str,
    webhook: &IncomingWebhook,
    matched: Value,
    state: Map<String, Value>,
    variables: &ScriptVariables,
    now_ms: u64,
) -> Result<ScriptResult> {
    let ast = compile_script(script)?;
    evaluate_webhook_ast(
        &ast,
        webhook_value(webhook),
        matched,
        state,
        variables,
        now_ms,
    )
}

pub fn evaluate_webhook_ast(
    ast: &AST,
    webhook_data: Value,
    matched: Value,
    state: Map<String, Value>,
    variables: &ScriptVariables,
    now_ms: u64,
) -> Result<ScriptResult> {
    let engine = shared_engine();
    let mut scope = Scope::new();
    let overlay = Overlay(Arc::new(Mutex::new(Vec::new())));
    let outbound = Arc::new(Mutex::new(Vec::new()));
    scope.push("overlay", overlay.clone());
    scope.push("discord", DiscordApi(Arc::clone(&outbound)));
    scope.push("http", WebhookApi(Arc::clone(&outbound)));
    scope.push_constant_dynamic("vars", dynamic(&variables.vars)?);
    scope.push_constant_dynamic("secret", dynamic(&variables.secrets)?);
    scope.push_constant_dynamic("webhook", dynamic(webhook_data)?);
    scope.push_constant_dynamic("matched", dynamic(matched)?);
    scope.push_constant("now_ms", i64::try_from(now_ms)?);
    scope.push_dynamic("state", dynamic(state)?);
    let result: Dynamic = engine
        .eval_ast_with_scope(&mut scope, ast)
        .map_err(|e| anyhow!(scrub_secrets(&e.to_string(), &variables.secrets)))?;
    let output = if result.is_unit() {
        String::new()
    } else {
        result
            .try_cast::<String>()
            .ok_or_else(|| anyhow!("Script must return a string or ()"))?
    };
    let output = scrub_secrets(&output, &variables.secrets);
    anyhow::ensure!(output.len() <= 4096, "Script output exceeds 4 KiB");
    let state = read_map(&scope, "state")?;
    Ok(ScriptResult {
        state,
        viewer: Map::new(),
        output,
        alerts: overlay.0.lock().clone(),
        outbound: outbound.lock().clone(),
    })
}

pub fn evaluate(
    script: &str,
    message: &IncomingChatMessage,
    captures: Vec<String>,
    state: Map<String, Value>,
    viewer: Map<String, Value>,
    variables: &ScriptVariables,
    now_ms: u64,
) -> Result<ScriptResult> {
    let ast = compile_script(script)?;
    evaluate_ast(&ast, message, captures, state, viewer, variables, now_ms)
}

pub fn evaluate_ast(
    ast: &AST,
    message: &IncomingChatMessage,
    captures: Vec<String>,
    state: Map<String, Value>,
    viewer: Map<String, Value>,
    variables: &ScriptVariables,
    now_ms: u64,
) -> Result<ScriptResult> {
    let engine = shared_engine();
    let mut scope = Scope::new();
    let overlay = Overlay(Arc::new(Mutex::new(Vec::new())));
    let outbound = Arc::new(Mutex::new(Vec::new()));
    scope.push("overlay", overlay.clone());
    scope.push("discord", DiscordApi(Arc::clone(&outbound)));
    scope.push("http", WebhookApi(Arc::clone(&outbound)));
    scope.push_constant_dynamic("vars", dynamic(&variables.vars)?);
    scope.push_constant_dynamic("secret", dynamic(&variables.secrets)?);
    scope.push_constant_dynamic("message", dynamic(serde_json::json!({
        "platform": message.source.as_str(), "id": message.external_id,
        "author": message.author, "user_id": message.user_id.as_deref().unwrap_or(""), "text": message.text,
    }))?);
    scope.push_constant_dynamic("captures", dynamic(captures)?);
    scope.push_constant("now_ms", i64::try_from(now_ms)?);
    scope.push_dynamic("state", dynamic(state)?);
    scope.push_dynamic("viewer", dynamic(viewer)?);
    let result: Dynamic = engine
        .eval_ast_with_scope(&mut scope, ast)
        .map_err(|e| anyhow!(scrub_secrets(&e.to_string(), &variables.secrets)))?;
    let output = if result.is_unit() {
        String::new()
    } else {
        result
            .try_cast::<String>()
            .ok_or_else(|| anyhow!("Script must return a string or ()"))?
    };
    let output = scrub_secrets(&output, &variables.secrets);
    anyhow::ensure!(output.len() <= 4096, "Script output exceeds 4 KiB");
    let state = read_map(&scope, "state")?;
    let viewer = read_map(&scope, "viewer")?;
    anyhow::ensure!(
        message.user_id.is_some() || viewer.is_empty(),
        "Viewer storage requires a platform user ID"
    );
    Ok(ScriptResult {
        state,
        viewer,
        output,
        alerts: overlay.0.lock().clone(),
        outbound: outbound.lock().clone(),
    })
}
