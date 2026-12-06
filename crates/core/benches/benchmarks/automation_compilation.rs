use criterion::{BenchmarkId, Criterion, Throughput};
use reqwest::Client;
use rtmp_core::chat::automations::{
    self, AutomationDefinition, AutomationEngine, AutomationTrigger, IncomingWebhook, InternalEvent,
};
use rtmp_core::chat::{IncomingChatMessage, Source};
use rtmp_core::config::AppConfig;
use rtmp_core::db;
use rtmp_core::server::preview::{StreamState, StreamStatus};
use std::collections::HashMap;
use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;

const RULES_PER_TRIGGER: usize = 16;
const MATCHING_RULES_PER_TRIGGER: usize = 4;
const TOTAL_RULES: usize = RULES_PER_TRIGGER * 3;

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before UNIX_EPOCH")
            .as_nanos();
        let sequence = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rtmp-core-bench-{prefix}-{}-{unique}-{sequence}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create benchmark temp directory");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn chat_script(index: usize) -> String {
    format!(
        r#"let count = if state.contains("count") {{ state.count }} else {{ 0 }};
state.count = count + 1;
let arg = if captures.len() > 1 {{ captures[1] }} else {{ "0" }};
"chat-{index}:" + message.author + ":" + arg + ":" + state.count.to_string()"#
    )
}

fn webhook_script(index: usize) -> String {
    format!(
        r#"let count = if state.contains("count") {{ state.count }} else {{ 0 }};
state.count = count + 1;
"webhook-{index}:" + webhook.event_type + ":" + state.count.to_string()"#
    )
}

fn internal_script(index: usize) -> String {
    format!(
        r#"let count = if state.contains("count") {{ state.count }} else {{ 0 }};
state.count = count + 1;
"internal-{index}:" + event.type + ":" + state.count.to_string()"#
    )
}

fn build_mixed_rules() -> Vec<AutomationDefinition> {
    let mut rules = Vec::with_capacity(TOTAL_RULES);
    for index in 0..RULES_PER_TRIGGER {
        let chat_pattern = if index < MATCHING_RULES_PER_TRIGGER {
            r"(?i)^!bench-hit(?:\s+(\d+))?.*$".to_owned()
        } else {
            format!(r"(?i)^!other-command-{index}(?:\s+(\w+))?$")
        };
        rules.push(AutomationDefinition {
            name: format!("Chat Rule {index}"),
            trigger: AutomationTrigger::Chat,
            pattern: chat_pattern,
            script: chat_script(index),
            enabled: true,
            consume: false,
        });

        let webhook_pattern = if index < MATCHING_RULES_PER_TRIGGER {
            "event_type == 'bench.hit' && payload.tier >= `1`".to_owned()
        } else {
            format!("event_type == 'other.event.{index}' && payload.active == `true`")
        };
        rules.push(AutomationDefinition {
            name: format!("Webhook Rule {index}"),
            trigger: AutomationTrigger::Webhook,
            pattern: webhook_pattern,
            script: webhook_script(index),
            enabled: true,
            consume: false,
        });

        let internal_pattern = if index < MATCHING_RULES_PER_TRIGGER {
            "type == 'bench.hit' && count >= `1`".to_owned()
        } else {
            format!("type == 'other.internal.{index}' && ready == `true`")
        };
        rules.push(AutomationDefinition {
            name: format!("Internal Rule {index}"),
            trigger: AutomationTrigger::Internal,
            pattern: internal_pattern,
            script: internal_script(index),
            enabled: true,
            consume: false,
        });
    }
    rules
}

fn synthetic_chat(seq: u64, should_match: bool) -> IncomingChatMessage {
    IncomingChatMessage {
        source: Source::Twitch,
        external_id: format!("bench-chat-{seq}"),
        author: "bench_viewer".to_owned(),
        user_id: Some("bench-viewer-1".to_owned()),
        text: if should_match {
            format!("!bench-hit {seq}")
        } else {
            format!("ordinary chat message {seq}")
        },
        parts: Vec::new(),
        avatar_url: None,
        sent_at: None,
    }
}

fn synthetic_webhook(seq: u64, should_match: bool) -> IncomingWebhook {
    let (event_type, body) = if should_match {
        (
            "bench.hit".to_owned(),
            format!(r#"{{"event_type":"bench.hit","tier":2,"seq":{seq}}}"#),
        )
    } else {
        (
            "bench.miss".to_owned(),
            format!(r#"{{"event_type":"bench.miss","tier":0,"seq":{seq}}}"#),
        )
    };
    IncomingWebhook {
        platform: "kick".to_owned(),
        external_id: format!("bench-webhook-{seq}"),
        event_type,
        content_type: Some("application/json".to_owned()),
        headers: HashMap::new(),
        body,
    }
}

fn synthetic_internal(seq: u64, should_match: bool) -> InternalEvent {
    if should_match {
        InternalEvent::new(
            "bench.hit",
            format!("bench-internal-{seq}"),
            serde_json::json!({ "count": 2, "seq": seq }),
        )
    } else {
        InternalEvent::new(
            "bench.miss",
            format!("bench-internal-{seq}"),
            serde_json::json!({ "count": 0, "seq": seq }),
        )
    }
}

async fn setup_engine(
    db_path: &Path,
) -> (
    AutomationEngine,
    watch::Sender<StreamStatus>,
    watch::Sender<Arc<AppConfig>>,
) {
    let database = db::connect(db_path).await.expect("connect benchmark db");
    db::run_migrations(&database)
        .await
        .expect("run migrations for benchmark db");
    let rules = automations::validate_definitions(build_mixed_rules())
        .await
        .expect("validate benchmark rules");
    automations::replace_all_validated(&database, rules)
        .await
        .expect("seed benchmark rules");

    let (status_tx, status_rx) = watch::channel(StreamStatus {
        state: StreamState::Live,
    });
    let (config_tx, config_rx) = watch::channel(Arc::new(AppConfig::default()));
    let engine = AutomationEngine::new(database, status_rx, config_rx, Client::new());

    // Warm the engine on unchanged rules before measuring dispatch.
    let _ = engine
        .process_message(&synthetic_chat(0, false))
        .await
        .expect("warm chat dispatch");
    let _ = engine
        .process_webhook(&synthetic_webhook(0, false))
        .await
        .expect("warm webhook dispatch");
    let _ = engine
        .process_internal_event(&synthetic_internal(0, false))
        .await
        .expect("warm internal dispatch");

    (engine, status_tx, config_tx)
}

pub fn register(criterion: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("build tokio runtime");

    let temp_dir = TempDir::new("automation-compilation");
    let db_path = temp_dir.path().join("automations.sqlite3");
    let (engine, _status_tx, _config_tx) = runtime.block_on(setup_engine(&db_path));

    let mut group = criterion.benchmark_group("bench_automation_dispatch");
    group.sample_size(20);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(3));
    group.throughput(Throughput::Elements(1));

    let sequence = AtomicU64::new(1);

    for (label, should_match) in [("match_0", false), ("match_25pct", true)] {
        let param = format!("rules_{TOTAL_RULES}_{label}");

        group.bench_with_input(
            BenchmarkId::new("chat", &param),
            &should_match,
            |bencher, &hit| {
                bencher.iter(|| {
                    let seq = sequence.fetch_add(1, Ordering::Relaxed);
                    let msg = synthetic_chat(seq, hit);
                    let outcome = runtime
                        .block_on(engine.process_message(&msg))
                        .expect("process chat")
                        .expect("unique chat message");
                    black_box((outcome.executed, outcome.succeeded, outcome.failed));
                });
            },
        );

        group.bench_with_input(
            BenchmarkId::new("webhook", &param),
            &should_match,
            |bencher, &hit| {
                bencher.iter(|| {
                    let seq = sequence.fetch_add(1, Ordering::Relaxed);
                    let webhook = synthetic_webhook(seq, hit);
                    let outcome = runtime
                        .block_on(engine.process_webhook(&webhook))
                        .expect("process webhook")
                        .expect("unique webhook");
                    black_box((outcome.executed, outcome.succeeded, outcome.failed));
                });
            },
        );

        group.bench_with_input(
            BenchmarkId::new("internal", &param),
            &should_match,
            |bencher, &hit| {
                bencher.iter(|| {
                    let seq = sequence.fetch_add(1, Ordering::Relaxed);
                    let event = synthetic_internal(seq, hit);
                    let outcome = runtime
                        .block_on(engine.process_internal_event(&event))
                        .expect("process internal event")
                        .expect("unique internal event");
                    black_box((outcome.executed, outcome.succeeded, outcome.failed));
                });
            },
        );
    }

    group.finish();
}
