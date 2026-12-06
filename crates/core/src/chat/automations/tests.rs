use super::*;
use crate::{
    chat::{ChatHandle, EnqueueOutcome, Source},
    metrics::Metrics,
    server::preview::{StreamState, StreamStatus},
};
use reqwest::Client;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use tokio::sync::watch;

static SEQUENCE: AtomicU64 = AtomicU64::new(1);
async fn database() -> (toasty::Db, std::path::PathBuf) {
    let path = std::env::temp_dir().join(format!(
        "rtmp-automations-{}-{}-{}.sqlite3",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let db = crate::db::connect(&path).await.unwrap();
    crate::db::run_migrations(&db).await.unwrap();
    (db, path)
}
fn message(id: &str) -> IncomingChatMessage {
    IncomingChatMessage {
        source: Source::Twitch,
        external_id: id.into(),
        author: "Viewer".into(),
        user_id: Some("123".into()),
        text: "!point".into(),
        parts: vec![],
        avatar_url: None,
        sent_at: None,
    }
}
fn definition() -> AutomationDefinition {
    AutomationDefinition {
        name: "Points".into(),
        trigger: AutomationTrigger::Chat,
        pattern: "(?i)^!point$".into(),
        script: runtime::POINTS_SCRIPT.into(),
        enabled: true,
        consume: true,
    }
}

#[test]
fn example_script_runs_with_and_without_a_viewer_id() {
    let mut rule = definition();
    rule.pattern = r"(?i)^!point(?:\s+(\w+))?$".into();
    rule.script = runtime::EXAMPLE_SCRIPT.into();
    let mut incoming = message("example");
    let no_secrets = runtime::ScriptVariables::default();
    let result = runtime::test_message(&rule, &incoming, &no_secrets)
        .unwrap()
        .unwrap();
    assert_eq!(result.state["total"], 1);
    assert_eq!(result.viewer["visits"], 1);
    assert_eq!(result.alerts.len(), 1);
    assert!(result.output.starts_with("Viewer rolled "));

    incoming.user_id = None;
    let result = runtime::test_message(&rule, &incoming, &no_secrets)
        .unwrap()
        .unwrap();
    assert!(result.viewer.is_empty());
    assert_eq!(result.alerts.len(), 1);
}
async fn data(db: &toasty::Db, id: u64, scope: &str) -> Map<String, Value> {
    load_data(&mut db.clone(), id, scope).await.unwrap()
}
async fn handle(db: &toasty::Db, status: watch::Receiver<StreamStatus>) -> ChatHandle {
    handle_with_variables(db, status, BTreeMap::new()).await
}
async fn handle_with_variables(
    db: &toasty::Db,
    status: watch::Receiver<StreamStatus>,
    variables: BTreeMap<String, crate::config::EventVariable>,
) -> ChatHandle {
    let config = AppConfig {
        event_variables: variables,
        ..AppConfig::default()
    };
    let (_, config_rx) = watch::channel(Arc::new(config));
    ChatHandle::spawn_with_database(
        db.clone(),
        1,
        15,
        Client::new(),
        Arc::new(Metrics::default()),
        status,
        config_rx,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn repeated_text_is_filtered_before_automation() {
    let (db, _) = database().await;
    let (_status, rx) = watch::channel(StreamStatus {
        state: StreamState::Live,
    });
    let handle = handle(&db, rx).await;
    handle.save_automation(None, definition()).await.unwrap();
    assert_eq!(
        handle.enqueue(message("one")).await.unwrap(),
        EnqueueOutcome::Accepted
    );
    let mut repeated = message("two");
    repeated.text = "  !POINT  ".into();
    assert_eq!(
        handle.enqueue(repeated).await.unwrap(),
        EnqueueOutcome::Duplicate
    );
    let mut other = message("three");
    other.user_id = Some("other".into());
    assert_eq!(
        handle.enqueue(other).await.unwrap(),
        EnqueueOutcome::Accepted
    );
    assert_eq!(handle.automations().await.unwrap().recent.len(), 2);
}

#[tokio::test]
async fn scripts_are_gated_by_live_state_and_enabled_flag() {
    let (db, _) = database().await;
    let (status, rx) = watch::channel(StreamStatus {
        state: StreamState::Offline,
    });
    let handle = handle(&db, rx).await;
    let mut rule = definition();
    rule.pattern = "(?i)^!point".into();
    handle.save_automation(None, rule).await.unwrap();
    let distinct = |id: &str| {
        let mut incoming = message(id);
        incoming.text = format!("!point {id}");
        incoming
    };
    let id = handle.automations().await.unwrap().automations[0].id;
    handle.enqueue(distinct("offline")).await.unwrap();
    assert!(handle.automations().await.unwrap().recent.is_empty());
    status.send_replace(StreamStatus {
        state: StreamState::PreviewReady,
    });
    handle.enqueue(distinct("preview")).await.unwrap();
    assert!(handle.automations().await.unwrap().recent.is_empty());
    status.send_replace(StreamStatus {
        state: StreamState::Live,
    });
    // A message already displayed while offline must not be executed on redelivery.
    assert_eq!(
        handle.enqueue(distinct("offline")).await.unwrap(),
        EnqueueOutcome::Duplicate
    );
    handle.clear_messages().await.unwrap();
    handle.enqueue(distinct("live")).await.unwrap();
    assert_eq!(handle.snapshot().await.unwrap().queued, 0);
    assert_eq!(data(&db, id, "twitch:123").await["points"], 1);
    handle.toggle_automation(id, false).await.unwrap();
    handle.enqueue(distinct("disabled")).await.unwrap();
    assert_eq!(data(&db, id, "twitch:123").await["points"], 1);
    handle.toggle_automation(id, true).await.unwrap();
    status.send_replace(StreamStatus {
        state: StreamState::Offline,
    });
    handle.enqueue(distinct("stopped")).await.unwrap();
    assert_eq!(handle.automations().await.unwrap().recent.len(), 1);
}

#[tokio::test]
async fn generic_data_is_isolated_per_automation_and_platform_account_and_survives_reopen() {
    let (db, path) = database().await;
    save(&db, None, definition()).await.unwrap();
    let id = snapshot(&db).await.unwrap().automations[0].id;
    let no_secrets = runtime::ScriptVariables::default();
    process(&db, &message("first"), &no_secrets).await.unwrap();
    let mut renamed = message("renamed");
    renamed.author = "New name".into();
    process(&db, &renamed, &no_secrets).await.unwrap();
    let mut other = message("youtube");
    other.source = Source::YouTube;
    process(&db, &other, &no_secrets).await.unwrap();
    assert_eq!(data(&db, id, "twitch:123").await["points"], 2);
    assert_eq!(data(&db, id, "youtube:123").await["points"], 1);
    save(&db, None, definition()).await.unwrap();
    let second = snapshot(&db).await.unwrap().automations[1].id;
    assert!(data(&db, second, "twitch:123").await.is_empty());
    let reopened = crate::db::connect(&path).await.unwrap();
    assert_eq!(data(&reopened, id, "twitch:123").await["points"], 2);
    let mut updated = definition();
    updated.script = "viewer.points += 10; ()".into();
    save(&db, Some(id), updated).await.unwrap();
    assert_eq!(data(&db, id, "twitch:123").await["points"], 2);
    delete(&db, id).await.unwrap();
    assert!(data(&db, id, "twitch:123").await.is_empty());
    assert!(was_processed(&db, &message("first")).await.unwrap());
}

#[tokio::test]
async fn captures_and_shared_state_work_without_giveaway_specific_code() {
    let (db, _) = database().await;
    let rule = AutomationDefinition { name: "Counter".into(), trigger: AutomationTrigger::Chat, pattern: r"^!add (\d+)$".into(),
        script: "state.total = if state.contains(\"total\") { state.total } else { 0 }; state.total += parse_int(captures[1]); state.total.to_string()".into(),
        enabled: true, consume: false };
    save(&db, None, rule).await.unwrap();
    let mut incoming = message("add");
    incoming.text = "!add 7".into();
    incoming.user_id = None;
    let outcome = process(&db, &incoming, &runtime::ScriptVariables::default())
        .await
        .unwrap();
    assert!(outcome.executed);
    assert_eq!((outcome.succeeded, outcome.failed), (1, 0));
    assert!(!outcome.consumed);
    assert_eq!(snapshot(&db).await.unwrap().recent[0].output, "7");
}

#[tokio::test]
async fn script_errors_discard_partial_state_and_do_not_stop_other_rules() {
    let (db, _) = database().await;
    let mut bad = definition();
    bad.name = "Broken".into();
    bad.script = "state.counter = 99; viewer.points = 500; throw \"broken script\";".into();
    save(&db, None, bad).await.unwrap();
    save(&db, None, definition()).await.unwrap();
    let ids: Vec<_> = snapshot(&db)
        .await
        .unwrap()
        .automations
        .iter()
        .map(|a| a.id)
        .collect();
    let outcome = process(
        &db,
        &message("errors"),
        &runtime::ScriptVariables::default(),
    )
    .await
    .unwrap();
    assert!(outcome.consumed);
    assert_eq!((outcome.succeeded, outcome.failed), (1, 1));
    assert!(data(&db, ids[0], "global").await.is_empty());
    assert!(data(&db, ids[0], "twitch:123").await.is_empty());
    assert_eq!(data(&db, ids[1], "twitch:123").await["points"], 1);
    assert!(
        snapshot(&db)
            .await
            .unwrap()
            .recent
            .iter()
            .any(|r| r.error.contains("broken script"))
    );
}

#[tokio::test]
async fn database_failure_rolls_back_state_and_execution_ledger() {
    let (db, _) = database().await;
    save(&db, None, definition()).await.unwrap();
    let id = snapshot(&db).await.unwrap().automations[0].id;
    let mut conn = db.clone();
    toasty::sql::statement("CREATE TRIGGER fail_execution BEFORE INSERT ON chat_automation_runs BEGIN SELECT RAISE(ABORT, 'test failure'); END").exec(&mut conn).await.unwrap();
    assert!(
        process(&db, &message("retry"), &runtime::ScriptVariables::default())
            .await
            .is_err()
    );
    assert!(data(&db, id, "twitch:123").await.is_empty());
    assert!(!was_processed(&db, &message("retry")).await.unwrap());
    toasty::sql::statement("DROP TRIGGER fail_execution")
        .exec(&mut conn)
        .await
        .unwrap();
    process(&db, &message("retry"), &runtime::ScriptVariables::default())
        .await
        .unwrap();
    assert_eq!(data(&db, id, "twitch:123").await["points"], 1);
}

#[tokio::test]
async fn duplicate_messages_do_not_execute_after_seen_eviction_or_restart() {
    let (db, _) = database().await;
    let (_, rx) = watch::channel(StreamStatus {
        state: StreamState::Live,
    });
    let chat = handle(&db, rx.clone()).await;
    chat.save_automation(None, definition()).await.unwrap();
    chat.enqueue(message("original")).await.unwrap();
    for index in 0..10 {
        let mut incoming = message(&format!("ordinary-{index}"));
        incoming.text = "hello".into();
        chat.enqueue(incoming).await.unwrap();
    }
    let restarted = handle(&db, rx).await;
    assert_eq!(
        restarted.enqueue(message("original")).await.unwrap(),
        EnqueueOutcome::Duplicate
    );
    assert_eq!(restarted.automations().await.unwrap().recent.len(), 1);
}

#[test]
fn runtime_bounds_execution_and_rejects_invalid_definitions() {
    let mut rule = definition();
    rule.pattern = "[".into();
    assert!(runtime::validate(&rule).is_err());
    rule = definition();
    rule.script = "if {".into();
    assert!(runtime::validate(&rule).is_err());
    let no_secrets = runtime::ScriptVariables::default();
    let error = runtime::evaluate(
        "loop {}",
        &message("loop"),
        vec![],
        Map::new(),
        Map::new(),
        &no_secrets,
        1,
    )
    .err()
    .unwrap();
    assert!(error.to_string().contains("operations"), "{error}");
    assert!(
        runtime::evaluate(
            "import \"/etc/passwd\" as x;",
            &message("import"),
            vec![],
            Map::new(),
            Map::new(),
            &no_secrets,
            1
        )
        .is_err()
    );
    let mut incoming = message("anonymous");
    incoming.user_id = None;
    assert!(
        runtime::evaluate(
            "viewer.points = 1; ()",
            &incoming,
            vec![],
            Map::new(),
            Map::new(),
            &no_secrets,
            1
        )
        .is_err()
    );
}

#[test]
fn giveaway_and_points_are_ordinary_scripts() {
    let no_secrets = runtime::ScriptVariables::default();
    for script in [runtime::GIVEAWAY_SCRIPT, runtime::POINTS_SCRIPT] {
        let result = runtime::evaluate(
            script,
            &message("examples"),
            vec![],
            Map::new(),
            Map::new(),
            &no_secrets,
            1,
        )
        .unwrap();
        assert!(!result.output.is_empty());
        assert!(!result.viewer.is_empty());
    }
}

#[test]
fn draft_test_runs_with_captures_and_fresh_state() {
    let mut draft = definition();
    draft.pattern = "^!(point)$".into();
    draft.script =
        r#"state.command = captures[1]; viewer.points = if viewer.contains("points") { viewer.points + 1 } else { 1 }; message.author + ": " + message.text"#
            .into();
    let incoming = message("test");
    let no_secrets = runtime::ScriptVariables::default();
    for _ in 0..2 {
        let result = runtime::test_message(&draft, &incoming, &no_secrets)
            .unwrap()
            .unwrap();
        assert_eq!(result.output, "Viewer: !point");
        assert_eq!(result.state["command"], "point");
        assert_eq!(result.viewer["points"], 1);
    }
}

#[test]
fn draft_test_reports_mismatch_and_runtime_errors() {
    let mut draft = definition();
    draft.script = "asqfwf44fq".into();
    let mut incoming = message("test");
    let no_secrets = runtime::ScriptVariables::default();
    incoming.text = "unmatched".into();
    assert!(
        runtime::test_message(&draft, &incoming, &no_secrets)
            .unwrap()
            .is_none()
    );
    incoming.text = "!point".into();
    let error = runtime::test_message(&draft, &incoming, &no_secrets)
        .err()
        .unwrap();
    assert!(error.to_string().contains("asqfwf44fq"));
    draft.script = "let =".into();
    assert!(runtime::test_message(&draft, &incoming, &no_secrets).is_err());
}

#[test]
fn overlay_actions_are_bounded_and_do_not_replace_text_output() {
    let no_secrets = runtime::ScriptVariables::default();
    let script = r#"
        overlay.show(#{text: message.author + " WON!", duration_ms: 8000});
        viewer.winner = true;
        "Winner recorded"
    "#;
    let result = runtime::evaluate(
        script,
        &message("alert"),
        vec![],
        Map::new(),
        Map::new(),
        &no_secrets,
        1,
    )
    .unwrap();
    assert_eq!(result.output, "Winner recorded");
    assert_eq!(result.viewer["winner"], true);
    assert_eq!(result.alerts.len(), 1);
    assert_eq!(result.alerts[0].text, "Viewer WON!");
    let positioned = runtime::evaluate(
        "overlay.show(#{image: \"winner.gif\", position: #{x: -30, y: 10, width: 25, height: 30}, duration_ms: 1000});",
        &message("positioned"),
        vec![],
        Map::new(),
        Map::new(),
        &no_secrets,
        1,
    )
    .unwrap();
    assert_eq!(positioned.alerts[0].position.as_ref().unwrap().x, -30);
    for invalid in [
        "overlay.show(#{text: \"x\", duration_ms: 0});",
        "overlay.show(#{duration_ms: 1000});",
        "overlay.show(#{image: \"../secret\", duration_ms: 1000});",
        "overlay.show(#{text: \"x\", duration_ms: 1000, typo: true});",
        "overlay.show(#{text: \"x\", position: #{x: 80, y: 0, width: 30, height: 10}, duration_ms: 1000});",
        "overlay.show(#{text: \"x\", position: #{x: 0, y: 0, width: 0, height: 10}, duration_ms: 1000});",
        "for i in 0..9 { overlay.show(#{text: \"x\", duration_ms: 1000}); }",
    ] {
        assert!(
            runtime::evaluate(
                invalid,
                &message("invalid"),
                vec![],
                Map::new(),
                Map::new(),
                &no_secrets,
                1
            )
            .is_err(),
            "{invalid}"
        );
    }
}

#[tokio::test]
async fn alerts_publish_after_commit_and_failed_scripts_publish_nothing() {
    let (db, _) = database().await;
    let (_status, rx) = watch::channel(StreamStatus {
        state: StreamState::Live,
    });
    let handle = handle(&db, rx).await;
    let mut rule = definition();
    rule.script =
        r#"viewer.winner = true; overlay.show(#{text: "Winner!", duration_ms: 1000}); "won""#
            .into();
    handle.save_automation(None, rule.clone()).await.unwrap();
    let id = handle.automations().await.unwrap().automations[0].id;
    let mut alerts = handle.subscribe_alerts();
    handle.enqueue(message("won")).await.unwrap();
    assert_eq!(alerts.try_recv().unwrap().text, "Winner!");
    assert_eq!(data(&db, id, "twitch:123").await["winner"], true);
    assert!(
        handle.subscribe_alerts().try_recv().is_err(),
        "New subscribers must not replay old alerts"
    );
    handle.enqueue(message("won")).await.unwrap();
    assert!(
        alerts.try_recv().is_err(),
        "Duplicate messages must not emit alerts"
    );
    rule.script = r#"viewer.failed = true; overlay.show(#{text: "Never play", duration_ms: 1000}); throw "failed";"#.into();
    handle
        .save_automation(Some(id), rule.clone())
        .await
        .unwrap();
    handle.enqueue(message("failed")).await.unwrap();
    assert!(alerts.try_recv().is_err());
    assert!(!data(&db, id, "twitch:123").await.contains_key("failed"));
    rule.script =
        r#"viewer.failed = true; overlay.show(#{image: "missing.png", duration_ms: 1000});"#.into();
    handle.save_automation(Some(id), rule).await.unwrap();
    handle.enqueue(message("missing")).await.unwrap();
    assert!(alerts.try_recv().is_err());
    assert!(!data(&db, id, "twitch:123").await.contains_key("failed"));
}

#[tokio::test]
async fn test_alerts_can_be_previewed_offline_and_missing_media_is_rejected() {
    let (db, _) = database().await;
    let (_status, rx) = watch::channel(StreamStatus {
        state: StreamState::Offline,
    });
    let handle = handle(&db, rx).await;
    let mut receiver = handle.subscribe_alerts();
    let test = |script: &str| {
        handle.test_automation(
            AutomationTrigger::Chat,
            "^hello$".into(),
            script.into(),
            "hello".into(),
            false,
        )
    };
    let draft =
        test(r#"viewer.count = 1; overlay.show(#{text: "Preview", duration_ms: 1000}); "done""#)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(draft.result.output, "done");
    assert_eq!(draft.result.viewer["count"], 1);
    assert_eq!(draft.preview.unwrap().unwrap(), 1);
    assert_eq!(receiver.try_recv().unwrap().text, "Preview");
    let draft = test(r#"overlay.show(#{image: "missing.png", duration_ms: 1000});"#)
        .await
        .unwrap()
        .unwrap();
    assert!(draft.preview.unwrap().is_err());
    assert!(receiver.try_recv().is_err());
    assert!(
        handle
            .test_automation(
                AutomationTrigger::Chat,
                "^other$".into(),
                "1".into(),
                "hello".into(),
                false,
            )
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        handle
            .test_automation(
                AutomationTrigger::Chat,
                "[".into(),
                "1".into(),
                "hello".into(),
                false,
            )
            .await
            .is_err()
    );
    assert!(handle.automations().await.unwrap().recent.is_empty());
}

#[tokio::test]
async fn shared_queue_respects_media_repeat_policy_and_duration() {
    let (db, _) = database().await;
    alerts::upload(&db, "winner.gif".into(), b"GIF89atest")
        .await
        .unwrap();
    alerts::set_allow_repeats(&db, "winner.gif", false)
        .await
        .unwrap();
    let queue = alerts::AlertQueue::new(db.clone());
    let alert = alerts::Alert {
        text: "first".into(),
        image: "winner.gif".into(),
        video: String::new(),
        sound: String::new(),
        position: None,
        duration_ms: 250,
    };
    assert_eq!(queue.enqueue(vec![alert.clone()]).await.unwrap(), 0);
    let mut first = queue.subscribe();
    let mut second = queue.subscribe();
    assert_eq!(queue.enqueue(vec![alert.clone()]).await.unwrap(), 2);
    assert_eq!(first.recv().await.unwrap().text, "first");
    assert_eq!(second.recv().await.unwrap().text, "first");
    assert_eq!(queue.enqueue(vec![alert.clone()]).await.unwrap(), 0);
    alerts::set_allow_repeats(&db, "winner.gif", true)
        .await
        .unwrap();
    let mut next = alert;
    next.text = "second".into();
    assert_eq!(queue.enqueue(vec![next]).await.unwrap(), 2);
    alerts::set_allow_repeats(&db, "winner.gif", false)
        .await
        .unwrap();
    let duplicate = alerts::Alert {
        text: "suppressed".into(),
        image: "winner.gif".into(),
        video: String::new(),
        sound: String::new(),
        position: None,
        duration_ms: 250,
    };
    assert_eq!(queue.enqueue(vec![duplicate]).await.unwrap(), 0);
    assert!(first.try_recv().is_err());
    let received = tokio::time::timeout(std::time::Duration::from_secs(2), first.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(received.text, "second");
    assert_eq!(second.recv().await.unwrap().text, "second");
}

#[tokio::test]
async fn media_library_preserves_bytes_and_checks_references() {
    use base64::Engine;
    let (db, _) = database().await;
    let bytes = b"GIF89aexample";
    alerts::upload(&db, "winner.gif".into(), bytes)
        .await
        .unwrap();
    let media = alerts::get(&db, "winner.gif").await.unwrap();
    assert_eq!(media.content_type, "image/gif");
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(media.data)
            .unwrap(),
        bytes
    );
    assert!(
        alerts::upload(&db, "winner.gif".into(), bytes)
            .await
            .is_err()
    );
    assert!(
        alerts::upload(&db, "../winner.gif".into(), bytes)
            .await
            .is_err()
    );
    assert!(
        alerts::upload(&db, "script.svg".into(), b"<svg></svg>")
            .await
            .is_err()
    );
    let mut alert = alerts::Alert {
        text: String::new(),
        image: "winner.gif".into(),
        video: String::new(),
        sound: String::new(),
        position: None,
        duration_ms: 1000,
    };
    alerts::validate_media(&db, &[alert.clone()]).await.unwrap();
    alert.sound = "winner.gif".into();
    assert!(alerts::validate_media(&db, &[alert]).await.is_err());
    alerts::upload(&db, "winner.mp4".into(), b"\0\0\0\x18ftypisomexample")
        .await
        .unwrap();
    let mut video_alert = alerts::Alert {
        text: String::new(),
        image: String::new(),
        video: "winner.mp4".into(),
        sound: String::new(),
        position: None,
        duration_ms: 1000,
    };
    assert_eq!(
        alerts::get(&db, "winner.mp4").await.unwrap().content_type,
        "video/mp4"
    );
    alerts::validate_media(&db, &[video_alert.clone()])
        .await
        .unwrap();
    video_alert.image = video_alert.video.clone();
    assert!(alerts::validate_media(&db, &[video_alert]).await.is_err());
}

#[tokio::test]
async fn webhook_automations_match_payload_and_event_type_and_gate_on_live_state() {
    let (db, _) = database().await;
    let (status, rx) = watch::channel(StreamStatus {
        state: StreamState::Offline,
    });
    let handle = handle(&db, rx).await;

    // A chat rule must not fire on webhooks, and a webhook rule must not fire on chat.
    handle.save_automation(None, definition()).await.unwrap();
    handle
        .save_automation(
            None,
            AutomationDefinition {
                name: "Kick Follow".into(),
                trigger: AutomationTrigger::Webhook,
                pattern: "platform == 'kick' && event_type == 'channel.followed' && payload.follower.username".into(),
                script: r#"
                    let count = if state.contains("follows") { state.follows } else { 0 };
                    state.follows = count + 1;
                    let follower = matched;
                    overlay.show(#{text: follower + " followed!", duration_ms: 3000});
                    follower + " (#" + state.follows.to_string() + ")"
                "#
                .into(),
                enabled: true,
                consume: true, // ignored for webhook rules
            },
        )
        .await
        .unwrap();

    let saved = handle.automations().await.unwrap().automations;
    assert_eq!(saved[1].definition.trigger, AutomationTrigger::Webhook);
    assert!(!saved[1].definition.consume);

    let mut headers = std::collections::HashMap::new();
    headers.insert("kick-event-type".into(), "channel.followed".into());
    headers.insert("kick-event-message-id".into(), "evt-1".into());
    headers.insert("content-type".into(), "application/json".into());
    let event = crate::chat::util::WebhookEvent {
        headers: headers.clone(),
        body: br#"{"follower":{"username":"Alice"}}"#.to_vec(),
    };
    let incoming = IncomingWebhook::from_event("kick", &event);
    assert_eq!(incoming.event_type, "channel.followed");
    assert_eq!(incoming.external_id, "evt-1");

    // Offline: does not execute.
    assert!(handle.process_webhook(incoming.clone()).await.unwrap());
    assert!(handle.automations().await.unwrap().recent.is_empty());

    // Live: executes, persists state, emits alert, and deduplicates repeat delivery.
    status.send_replace(StreamStatus {
        state: StreamState::Live,
    });
    let mut alerts = handle.subscribe_alerts();
    assert!(handle.process_webhook(incoming.clone()).await.unwrap());
    assert_eq!(alerts.try_recv().unwrap().text, "Alice followed!");
    let recent = handle.automations().await.unwrap().recent;
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0].automation_name, "Kick Follow");
    assert_eq!(recent[0].source, "webhook:kick");
    assert_eq!(recent[0].author, "channel.followed");
    assert_eq!(recent[0].output, "Alice (#1)");
    assert_eq!(data(&db, saved[1].id, "global").await["follows"], 1);

    // Duplicate delivery is skipped.
    assert!(!handle.process_webhook(incoming).await.unwrap());
    assert!(alerts.try_recv().is_err());
    assert_eq!(handle.automations().await.unwrap().recent.len(), 1);

    // Chat message containing "channel.followed" must not trigger webhook rule.
    let mut chat_msg = message("chat-follow");
    chat_msg.text = "channel.followed".into();
    handle.enqueue(chat_msg).await.unwrap();
    assert_eq!(handle.automations().await.unwrap().recent.len(), 1);
}

#[tokio::test]
async fn webhook_draft_test_works_offline_with_example_script() {
    let (db, _) = database().await;
    let (_status, rx) = watch::channel(StreamStatus {
        state: StreamState::Offline,
    });
    let handle = handle(&db, rx).await;
    let draft = handle
        .test_automation(
            AutomationTrigger::Webhook,
            "event_type == 'channel.followed'".into(),
            runtime::EXAMPLE_WEBHOOK_SCRIPT.into(),
            r#"{"event_type":"channel.followed","follower":{"username":"Bob"}}"#.into(),
            false,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(draft.result.output, "Webhook channel.followed (#1)");
    assert_eq!(draft.result.state["total"], 1);
    assert_eq!(draft.result.alerts.len(), 1);

    // Non-matching JMESPath returns None, and invalid JMESPath returns Err.
    assert!(
        handle
            .test_automation(
                AutomationTrigger::Webhook,
                "event_type == 'other'".into(),
                runtime::EXAMPLE_WEBHOOK_SCRIPT.into(),
                r#"{"event_type":"channel.followed"}"#.into(),
                false,
            )
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        handle
            .test_automation(
                AutomationTrigger::Webhook,
                "event_type ==".into(),
                runtime::EXAMPLE_WEBHOOK_SCRIPT.into(),
                r#"{"event_type":"channel.followed"}"#.into(),
                false,
            )
            .await
            .is_err()
    );
}

#[tokio::test]
async fn internal_events_run_offline_with_variables_secrets_and_redacted_preview() {
    let (db, _) = database().await;
    let (_status, rx) = watch::channel(StreamStatus {
        state: StreamState::Offline,
    });
    let variables = BTreeMap::from([
        (
            "discord_webhook".into(),
            crate::config::EventVariable {
                value: "https://192.0.2.1/api/webhooks/super-secret-token".into(),
                secret: true,
            },
        ),
        (
            "channel_tag".into(),
            crate::config::EventVariable {
                value: "[LIVE]".into(),
                secret: false,
            },
        ),
    ]);
    let handle = handle_with_variables(&db, rx, variables).await;

    // Test draft with isolated internal example script previews redacted outbound request.
    let draft = handle
        .test_automation(
            AutomationTrigger::Internal,
            "type == 'stream.started'".into(),
            runtime::EXAMPLE_INTERNAL_SCRIPT.into(),
            r#"{"type":"stream.started","targets":[{"name":"Twitch","public_url":"https://192.0.2.2/watch"}]}"#.into(),
            false,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(draft.result.output, "Queued Discord live announcement");
    assert_eq!(draft.outbound_preview.len(), 1);
    assert_eq!(draft.outbound_preview[0].url, "[redacted]");
    assert_eq!(draft.outbound_preview[0].body["content"], "Stream is live!");
    assert_eq!(
        draft.outbound_preview[0].body["embeds"][0]["description"],
        "[Twitch](https://192.0.2.2/watch)"
    );
    assert!(draft.outbound_delivery.is_none());

    // Internal rules run even while Offline, access var.<name> and secret.<name>, and scrub secrets from output.
    handle
        .save_automation(
            None,
            AutomationDefinition {
                name: "Inactivity reminder".into(),
                trigger: AutomationTrigger::Internal,
                pattern: "type == 'stream.inactive' && days >= `7`".into(),
                script: r#"
                    state.last_day = event.days;
                    http.post(secret.discord_webhook, #{ days: event.days, tag: vars.channel_tag }, #{ "X-Custom": "ok" });
                    vars.channel_tag + " " + secret.discord_webhook
                "#
                .into(),
                enabled: true,
                consume: false,
            },
        )
        .await
        .unwrap();

    let event = InternalEvent::new(
        "stream.inactive",
        "stream.inactive:100:7",
        serde_json::json!({ "days": 7, "last_ended_at": 100 }),
    );
    assert!(handle.process_internal_event(event.clone()).await.unwrap());
    let recent = handle.automations().await.unwrap().recent;
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0].source, "internal");
    assert_eq!(recent[0].author, "stream.inactive");
    assert_eq!(recent[0].output, "[LIVE] [redacted]");

    // Duplicate internal event is deduplicated.
    assert!(!handle.process_internal_event(event).await.unwrap());
}

#[test]
fn outbound_apis_validate_urls_headers_and_caps() {
    let variables = runtime::ScriptVariables {
        vars: BTreeMap::from([("prefix".into(), "Alert:".into())]),
        secrets: BTreeMap::from([("hook".into(), "https://192.0.2.1/hook".into())]),
    };
    let event = InternalEvent::new("stream.ended", "ended-1", serde_json::json!({}));
    let ok = runtime::evaluate_internal(
        r#"
            discord.send(secret.hook, vars.prefix + " Stream ended!");
            http.post(secret.hook, #{ ok: true }, #{ "X-Event": "ended" });
            "ok"
        "#,
        &event,
        Value::Bool(true),
        Map::new(),
        &variables,
        1,
    )
    .unwrap();
    assert_eq!(ok.outbound.len(), 2);
    assert_eq!(ok.outbound[0].kind, runtime::OutboundKind::Discord);
    assert_eq!(ok.outbound[0].body["content"], "Alert: Stream ended!");
    assert_eq!(ok.outbound[1].kind, runtime::OutboundKind::Webhook);
    assert_eq!(
        ok.outbound[1].headers.get("X-Event").map(String::as_str),
        Some("ended")
    );

    for invalid in [
        r#"discord.send("ftp://192.0.2.1/hook", "hi");"#,
        r#"discord.send(secret.hook, "   ");"#,
        r#"http.post(secret.hook, #{}, #{ "Host": "evil.example" });"#,
        r#"for i in 0..9 { discord.send(secret.hook, "hi"); }"#,
    ] {
        assert!(
            runtime::evaluate_internal(
                invalid,
                &event,
                Value::Bool(true),
                Map::new(),
                &variables,
                1,
            )
            .is_err(),
            "{invalid}"
        );
    }
}

#[tokio::test]
async fn media_library_allows_more_than_100_files() {
    let (db, _) = database().await;
    for index in 0..105 {
        alerts::upload(&db, format!("clip-{index:03}.gif"), b"GIF89aexample")
            .await
            .unwrap();
    }
    let exported = alerts::export_all(&db).await.unwrap();
    assert_eq!(exported.len(), 105);
    let validated = alerts::validate_import(exported).await.unwrap();
    assert_eq!(validated.len(), 105);
}

#[tokio::test]
async fn memory_snapshot_groups_and_orders_persistent_state() {
    let (db, _) = database().await;
    assert!(memory_snapshot(&db).await.unwrap().is_empty());

    save(
        &db,
        None,
        AutomationDefinition {
            name: "Points".into(),
            trigger: AutomationTrigger::Chat,
            pattern: "(?i)^!point$".into(),
            script: r#"
                state.total = (if state.contains("total") { state.total } else { 0 }) + 1;
                viewer.points = (if viewer.contains("points") { viewer.points } else { 0 }) + 1;
                "ok"
            "#
            .into(),
            enabled: true,
            consume: false,
        },
    )
    .await
    .unwrap();
    save(
        &db,
        None,
        AutomationDefinition {
            name: "Stateless".into(),
            trigger: AutomationTrigger::Chat,
            pattern: "^!noop$".into(),
            script: r#""noop""#.into(),
            enabled: true,
            consume: false,
        },
    )
    .await
    .unwrap();

    let vars = runtime::ScriptVariables::default();
    let msg_b = IncomingChatMessage {
        source: crate::chat::Source::YouTube,
        external_id: "m1".into(),
        author: "Bob".into(),
        user_id: Some("bob".into()),
        text: "!point".into(),
        parts: vec![],
        avatar_url: None,
        sent_at: None,
    };
    let msg_a = IncomingChatMessage {
        source: crate::chat::Source::Twitch,
        external_id: "m2".into(),
        author: "Alice".into(),
        user_id: Some("alice".into()),
        text: "!point".into(),
        parts: vec![],
        avatar_url: None,
        sent_at: None,
    };
    process(&db, &msg_b, &vars).await.unwrap();
    process(&db, &msg_a, &vars).await.unwrap();

    let groups = memory_snapshot(&db).await.unwrap();
    assert_eq!(groups.len(), 1);
    let group = &groups[0];
    assert_eq!(group.automation_name, "Points");
    assert_eq!(group.trigger, AutomationTrigger::Chat);
    let scopes: Vec<&str> = group.entries.iter().map(|e| e.scope.as_str()).collect();
    assert_eq!(scopes, vec!["global", "twitch:alice", "youtube:bob"]);
    assert_eq!(
        serde_json::from_str::<Value>(&group.entries[0].data).unwrap(),
        serde_json::json!({ "total": 2 })
    );
    assert_eq!(
        serde_json::from_str::<Value>(&group.entries[1].data).unwrap(),
        serde_json::json!({ "points": 1 })
    );

    delete(&db, group.automation_id).await.unwrap();
    assert!(memory_snapshot(&db).await.unwrap().is_empty());
}

fn test_webhook(id: &str, event_type: &str, tier: i64) -> IncomingWebhook {
    IncomingWebhook {
        platform: "kick".into(),
        external_id: id.into(),
        event_type: event_type.into(),
        content_type: Some("application/json".into()),
        headers: HashMap::new(),
        body: format!(r#"{{"event_type":"{event_type}","tier":{tier}}}"#),
    }
}

fn test_internal(id: &str, event_type: &str, count: i64) -> InternalEvent {
    InternalEvent::new(event_type, id, serde_json::json!({ "count": count }))
}

#[tokio::test]
async fn compiled_rules_group_by_trigger_and_reuse_across_warm_dispatches() {
    let (db, _) = database().await;
    let rules = vec![
        AutomationDefinition {
            name: "Chat A".into(),
            trigger: AutomationTrigger::Chat,
            pattern: r"^!ping$".into(),
            script: r#""chat-a""#.into(),
            enabled: true,
            consume: false,
        },
        AutomationDefinition {
            name: "Chat B".into(),
            trigger: AutomationTrigger::Chat,
            pattern: r"^!pong$".into(),
            script: r#""chat-b""#.into(),
            enabled: true,
            consume: false,
        },
        AutomationDefinition {
            name: "Chat Disabled".into(),
            trigger: AutomationTrigger::Chat,
            pattern: r"^!ping$".into(),
            script: r#""chat-disabled""#.into(),
            enabled: false,
            consume: false,
        },
        AutomationDefinition {
            name: "Webhook A".into(),
            trigger: AutomationTrigger::Webhook,
            pattern: "event_type == 'sub' && payload.tier >= `1`".into(),
            script: r#""webhook-a""#.into(),
            enabled: true,
            consume: false,
        },
        AutomationDefinition {
            name: "Webhook B".into(),
            trigger: AutomationTrigger::Webhook,
            pattern: "event_type == 'other'".into(),
            script: r#""webhook-b""#.into(),
            enabled: true,
            consume: false,
        },
        AutomationDefinition {
            name: "Internal A".into(),
            trigger: AutomationTrigger::Internal,
            pattern: "type == 'stream.started' && count >= `1`".into(),
            script: r#""internal-a""#.into(),
            enabled: true,
            consume: false,
        },
        AutomationDefinition {
            name: "Internal B".into(),
            trigger: AutomationTrigger::Internal,
            pattern: "type == 'stream.stopped'".into(),
            script: r#""internal-b""#.into(),
            enabled: true,
            consume: false,
        },
    ];
    let validated = validate_definitions(rules).await.unwrap();
    replace_all_validated(&db, validated).await.unwrap();

    let (_status_tx, status_rx) = watch::channel(StreamStatus {
        state: StreamState::Live,
    });
    let (_config_tx, config_rx) = watch::channel(Arc::new(AppConfig::default()));
    let engine = AutomationEngine::new(db.clone(), status_rx, config_rx, Client::new());

    assert_eq!(engine.compile_count(), 0);

    // First dispatch compiles the 6 enabled rules once, grouped by trigger.
    let mut miss_chat = message("chat-miss-1");
    miss_chat.text = "hello world".into();
    let outcome = engine.process_message(&miss_chat).await.unwrap().unwrap();
    assert!(!outcome.executed);
    assert_eq!(engine.compile_count(), 6);

    // Subsequent warm dispatches across all triggers compile zero rules.
    for i in 0..4 {
        let mut hit_chat = message(&format!("chat-hit-{i}"));
        hit_chat.text = "!ping".into();
        let chat_out = engine.process_message(&hit_chat).await.unwrap().unwrap();
        assert!(chat_out.executed);
        assert_eq!(chat_out.succeeded, 1);

        let wh_miss = engine
            .process_webhook(&test_webhook(&format!("wh-miss-{i}"), "unknown", 0))
            .await
            .unwrap()
            .unwrap();
        assert!(!wh_miss.executed);

        let wh_hit = engine
            .process_webhook(&test_webhook(&format!("wh-hit-{i}"), "sub", 2))
            .await
            .unwrap()
            .unwrap();
        assert!(wh_hit.executed);
        assert_eq!(wh_hit.succeeded, 1);

        let int_miss = engine
            .process_internal_event(&test_internal(&format!("int-miss-{i}"), "noop", 0))
            .await
            .unwrap()
            .unwrap();
        assert!(!int_miss.executed);

        let int_hit = engine
            .process_internal_event(&test_internal(&format!("int-hit-{i}"), "stream.started", 1))
            .await
            .unwrap()
            .unwrap();
        assert!(int_hit.executed);
        assert_eq!(int_hit.succeeded, 1);
    }

    assert_eq!(engine.compile_count(), 6);
}

#[tokio::test]
async fn compiled_cache_invalidates_on_save_toggle_delete_and_bulk_replace() {
    let (db, _) = database().await;
    save(
        &db,
        None,
        AutomationDefinition {
            name: "Rule A".into(),
            trigger: AutomationTrigger::Chat,
            pattern: r"^!cmd$".into(),
            script: r#""v1""#.into(),
            enabled: true,
            consume: false,
        },
    )
    .await
    .unwrap();
    save(
        &db,
        None,
        AutomationDefinition {
            name: "Rule B".into(),
            trigger: AutomationTrigger::Chat,
            pattern: r"^!other$".into(),
            script: r#""other""#.into(),
            enabled: true,
            consume: false,
        },
    )
    .await
    .unwrap();
    save(
        &db,
        None,
        AutomationDefinition {
            name: "Webhook W".into(),
            trigger: AutomationTrigger::Webhook,
            pattern: "event_type == 'ping'".into(),
            script: r#""pong""#.into(),
            enabled: true,
            consume: false,
        },
    )
    .await
    .unwrap();

    let ids: Vec<u64> = snapshot(&db)
        .await
        .unwrap()
        .automations
        .into_iter()
        .map(|a| a.id)
        .collect();
    let (id_a, id_b) = (ids[0], ids[1]);

    let (_status_tx, status_rx) = watch::channel(StreamStatus {
        state: StreamState::Live,
    });
    let (_config_tx, config_rx) = watch::channel(Arc::new(AppConfig::default()));
    let engine = AutomationEngine::new(db.clone(), status_rx, config_rx, Client::new());

    let cmd = |id: &str| {
        let mut msg = message(id);
        msg.text = "!cmd".into();
        msg
    };

    // Initial cold dispatch compiles 3 enabled rules.
    engine.process_message(&cmd("m1")).await.unwrap().unwrap();
    assert_eq!(engine.compile_count(), 3);
    assert_eq!(snapshot(&db).await.unwrap().recent[0].output, "v1");

    // Edit Rule A: only Rule A should recompile; untouched Rule B and Webhook W are reused.
    save(
        &db,
        Some(id_a),
        AutomationDefinition {
            name: "Rule A".into(),
            trigger: AutomationTrigger::Chat,
            pattern: r"^!cmd$".into(),
            script: r#""v2""#.into(),
            enabled: true,
            consume: false,
        },
    )
    .await
    .unwrap();
    engine.process_message(&cmd("m2")).await.unwrap().unwrap();
    assert_eq!(engine.compile_count(), 4);
    assert_eq!(snapshot(&db).await.unwrap().recent[0].output, "v2");

    // Warm dispatch compiles nothing.
    engine.process_message(&cmd("m3")).await.unwrap().unwrap();
    assert_eq!(engine.compile_count(), 4);

    // Toggle Rule A off: zero compilations, Rule A does not run.
    set_enabled(&db, id_a, false).await.unwrap();
    let out = engine.process_message(&cmd("m4")).await.unwrap().unwrap();
    assert!(!out.executed);
    assert_eq!(engine.compile_count(), 4);

    // Toggle Rule A back on: Rule A runs again.
    set_enabled(&db, id_a, true).await.unwrap();
    let out = engine.process_message(&cmd("m5")).await.unwrap().unwrap();
    assert!(out.executed);
    assert_eq!(snapshot(&db).await.unwrap().recent[0].output, "v2");
    let count_after_reenable = engine.compile_count();

    // Delete Rule A: zero compilations, Rule A no longer runs.
    delete(&db, id_a).await.unwrap();
    let out = engine.process_message(&cmd("m6")).await.unwrap().unwrap();
    assert!(!out.executed);
    assert_eq!(engine.compile_count(), count_after_reenable);

    // Delete Rule B as well, then bulk replace with a new rule.
    delete(&db, id_b).await.unwrap();
    let replacement = validate_definitions(vec![AutomationDefinition {
        name: "Replaced".into(),
        trigger: AutomationTrigger::Chat,
        pattern: r"^!cmd$".into(),
        script: r#""bulk-v3""#.into(),
        enabled: true,
        consume: false,
    }])
    .await
    .unwrap();
    replace_all_validated(&db, replacement).await.unwrap();

    let out = engine.process_message(&cmd("m7")).await.unwrap().unwrap();
    assert!(out.executed);
    assert_eq!(snapshot(&db).await.unwrap().recent[0].output, "bulk-v3");
    let count_after_replace = engine.compile_count();

    // Warm dispatch after bulk replace compiles nothing.
    let out = engine.process_message(&cmd("m8")).await.unwrap().unwrap();
    assert!(out.executed);
    assert_eq!(engine.compile_count(), count_after_replace);
}

#[tokio::test]
async fn compiled_execution_preserves_order_fresh_scopes_variables_limits_and_transactions() {
    let (db, _) = database().await;
    let rules = vec![
        // Rule 1: verifies fresh scope, reads current vars/secrets, increments state.
        AutomationDefinition {
            name: "First".into(),
            trigger: AutomationTrigger::Chat,
            pattern: r"^!check$".into(),
            script: r#"
                let leaked = if is_def_var("ephemeral") { "LEAKED" } else { "clean" };
                let ephemeral = 99;
                state.runs = (if state.contains("runs") { state.runs } else { 0 }) + 1;
                overlay.show(#{ text: "ok", duration_ms: 1000 });
                leaked + ":" + vars.greeting + ":" + secret.token + ":" + state.runs.to_string()
            "#
            .into(),
            enabled: true,
            consume: false,
        },
        // Rule 2: hits operation limit when triggered with !limit, otherwise succeeds in ID order.
        AutomationDefinition {
            name: "Second".into(),
            trigger: AutomationTrigger::Chat,
            pattern: r"^!(check|limit)$".into(),
            script: r#"
                if captures[1] == "limit" {
                    state.corrupted = true;
                    overlay.show(#{ text: "should-not-commit", duration_ms: 1000 });
                    loop {}
                }
                "second-ok"
            "#
            .into(),
            enabled: true,
            consume: false,
        },
    ];
    let validated = validate_definitions(rules).await.unwrap();
    replace_all_validated(&db, validated).await.unwrap();

    let (_status_tx, status_rx) = watch::channel(StreamStatus {
        state: StreamState::Live,
    });
    let mut initial_vars = BTreeMap::new();
    initial_vars.insert(
        "greeting".into(),
        crate::config::EventVariable {
            value: "hello".into(),
            secret: false,
        },
    );
    initial_vars.insert(
        "token".into(),
        crate::config::EventVariable {
            value: "super-secret-1".into(),
            secret: true,
        },
    );
    let (config_tx, config_rx) = watch::channel(Arc::new(AppConfig {
        event_variables: initial_vars,
        ..AppConfig::default()
    }));
    let engine = AutomationEngine::new(db.clone(), status_rx, config_rx, Client::new());

    let mut msg1 = message("check-1");
    msg1.text = "!check".into();
    let out1 = engine.process_message(&msg1).await.unwrap().unwrap();
    assert_eq!(out1.succeeded, 2);
    assert_eq!(out1.failed, 0);
    let compiled_after_first = engine.compile_count();
    assert_eq!(compiled_after_first, 2);

    // Recent runs are returned newest-first, so ID order is First then Second.
    let recent = snapshot(&db).await.unwrap().recent;
    assert_eq!(recent.len(), 2);
    assert_eq!(recent[1].automation_name, "First");
    assert_eq!(recent[1].output, "clean:hello:[redacted]:1");
    assert_eq!(recent[0].automation_name, "Second");
    assert_eq!(recent[0].output, "second-ok");

    // Update variables/secrets without touching rules: zero recompilations, new values take effect.
    let mut updated_vars = BTreeMap::new();
    updated_vars.insert(
        "greeting".into(),
        crate::config::EventVariable {
            value: "updated".into(),
            secret: false,
        },
    );
    updated_vars.insert(
        "token".into(),
        crate::config::EventVariable {
            value: "super-secret-2".into(),
            secret: true,
        },
    );
    config_tx.send_replace(Arc::new(AppConfig {
        event_variables: updated_vars,
        ..AppConfig::default()
    }));

    let mut msg2 = message("check-2");
    msg2.text = "!check".into();
    let out2 = engine.process_message(&msg2).await.unwrap().unwrap();
    assert_eq!(out2.succeeded, 2);
    assert_eq!(engine.compile_count(), compiled_after_first);
    let recent = snapshot(&db).await.unwrap().recent;
    assert_eq!(recent[1].output, "clean:updated:[redacted]:2");

    // Operation limit is enforced on the shared Engine + AST and rolls back failed rule state/alerts.
    let mut alert_rx = engine.subscribe_alerts();
    let mut limit_msg = message("limit-1");
    limit_msg.text = "!limit".into();
    let limit_out = engine.process_message(&limit_msg).await.unwrap().unwrap();
    assert_eq!(limit_out.succeeded, 0);
    assert_eq!(limit_out.failed, 1);
    assert!(alert_rx.try_recv().is_err());

    let second_id = snapshot(&db).await.unwrap().automations[1].id;
    assert!(data(&db, second_id, "global").await.is_empty());
    let latest_run = &snapshot(&db).await.unwrap().recent[0];
    assert_eq!(latest_run.automation_name, "Second");
    assert!(!latest_run.error.is_empty());
    assert_eq!(engine.compile_count(), compiled_after_first);
}

#[tokio::test]
async fn compiled_engine_preserves_live_state_gates_for_external_vs_internal_events() {
    let (db, _) = database().await;
    let rules = validate_definitions(vec![
        AutomationDefinition {
            name: "Chat".into(),
            trigger: AutomationTrigger::Chat,
            pattern: r"^!hi$".into(),
            script: r#""chat-ran""#.into(),
            enabled: true,
            consume: false,
        },
        AutomationDefinition {
            name: "Webhook".into(),
            trigger: AutomationTrigger::Webhook,
            pattern: "event_type == 'hi'".into(),
            script: r#""webhook-ran""#.into(),
            enabled: true,
            consume: false,
        },
        AutomationDefinition {
            name: "Internal".into(),
            trigger: AutomationTrigger::Internal,
            pattern: "type == 'stream.started'".into(),
            script: r#""internal-ran""#.into(),
            enabled: true,
            consume: false,
        },
    ])
    .await
    .unwrap();
    replace_all_validated(&db, rules).await.unwrap();

    let (status_tx, status_rx) = watch::channel(StreamStatus {
        state: StreamState::Offline,
    });
    let (_config_tx, config_rx) = watch::channel(Arc::new(AppConfig::default()));
    let engine = AutomationEngine::new(db.clone(), status_rx, config_rx, Client::new());

    let mut chat_msg = message("offline-chat");
    chat_msg.text = "!hi".into();
    assert!(
        !engine
            .process_message(&chat_msg)
            .await
            .unwrap()
            .unwrap()
            .executed
    );
    assert!(
        !engine
            .process_webhook(&test_webhook("offline-wh", "hi", 1))
            .await
            .unwrap()
            .unwrap()
            .executed
    );

    // Internal events bypass the live-state gate and execute while Offline.
    let int_out = engine
        .process_internal_event(&test_internal("offline-int", "stream.started", 1))
        .await
        .unwrap()
        .unwrap();
    assert!(int_out.executed);
    assert_eq!(int_out.succeeded, 1);
    let compiled_once = engine.compile_count();
    assert_eq!(compiled_once, 3);

    // Transition to Live: external chat & webhook now execute with zero recompilations.
    status_tx.send_replace(StreamStatus {
        state: StreamState::Live,
    });
    let mut live_chat = message("live-chat");
    live_chat.text = "!hi".into();
    assert!(
        engine
            .process_message(&live_chat)
            .await
            .unwrap()
            .unwrap()
            .executed
    );
    assert!(
        engine
            .process_webhook(&test_webhook("live-wh", "hi", 1))
            .await
            .unwrap()
            .unwrap()
            .executed
    );
    assert_eq!(engine.compile_count(), compiled_once);
}

#[tokio::test]
async fn alert_validation_and_enqueue_skip_metadata_reads_without_media_names() {
    let (db, _) = database().await;
    // Dropping the media table proves neither validate_media nor AlertQueue::enqueue
    // executes any query against automation_media when no media names are referenced.
    let mut conn = db.connection().await.unwrap();
    toasty::sql::statement("DROP TABLE automation_media")
        .exec(&mut conn)
        .await
        .unwrap();

    alerts::validate_media(&db, &[]).await.unwrap();

    let text_alert = alerts::Alert {
        text: "text only".into(),
        image: String::new(),
        video: String::new(),
        sound: String::new(),
        position: None,
        duration_ms: 250,
    };
    alerts::validate_media(&db, std::slice::from_ref(&text_alert))
        .await
        .unwrap();

    let queue = alerts::AlertQueue::new(db.clone());
    let mut listener = queue.subscribe();
    assert_eq!(queue.enqueue(Vec::new()).await.unwrap(), 0);
    assert_eq!(queue.enqueue(vec![text_alert.clone()]).await.unwrap(), 1);
    assert_eq!(listener.recv().await.unwrap().text, "text only");
}

#[tokio::test]
async fn alert_validation_checks_types_missing_files_and_chunked_distinct_names() {
    let (db, _) = database().await;
    alerts::upload(&db, "img.png".into(), b"\x89PNG\r\n\x1a\nbody")
        .await
        .unwrap();
    alerts::upload(&db, "clip.mp4".into(), b"\0\0\0\x18ftypisombody")
        .await
        .unwrap();
    alerts::upload(&db, "ding.ogg".into(), b"OggSbody")
        .await
        .unwrap();

    let valid = alerts::Alert {
        text: "combo".into(),
        image: "img.png".into(),
        video: "clip.mp4".into(),
        sound: "ding.ogg".into(),
        position: None,
        duration_ms: 1000,
    };
    // Repeated references across alerts validate cleanly.
    alerts::validate_media(&db, &[valid.clone(), valid.clone()])
        .await
        .unwrap();

    // Missing file error.
    let mut missing = valid.clone();
    missing.image = "missing.png".into();
    let err = alerts::validate_media(&db, &[missing]).await.unwrap_err();
    assert!(
        err.to_string()
            .contains("Missing or incorrect media type: missing.png")
    );

    // Type mismatch errors for every slot.
    let mut wrong_image = valid.clone();
    wrong_image.image = "ding.ogg".into();
    assert!(alerts::validate_media(&db, &[wrong_image]).await.is_err());

    let mut wrong_video = valid.clone();
    wrong_video.video = "img.png".into();
    assert!(alerts::validate_media(&db, &[wrong_video]).await.is_err());

    let mut wrong_sound = valid.clone();
    wrong_sound.sound = "clip.mp4".into();
    assert!(alerts::validate_media(&db, &[wrong_sound]).await.is_err());

    // More than one lookup chunk (> 500 distinct referenced names).
    let mut conn = db.connection().await.unwrap();
    let mut sql = String::from(
        "INSERT INTO automation_media (name, content_type, data, allow_repeats) VALUES ",
    );
    let extra_count = 510usize;
    for i in 0..extra_count {
        if i > 0 {
            sql.push(',');
        }
        sql.push_str(&format!("('bulk-{i}.png','image/png','',1)"));
    }
    toasty::sql::statement(&sql).exec(&mut conn).await.unwrap();

    let mut bulk_alerts: Vec<alerts::Alert> = (0..extra_count)
        .map(|i| alerts::Alert {
            text: String::new(),
            image: format!("bulk-{i}.png"),
            video: String::new(),
            sound: String::new(),
            position: None,
            duration_ms: 500,
        })
        .collect();
    alerts::validate_media(&db, &bulk_alerts).await.unwrap();

    // Missing file in the second chunk is still rejected.
    bulk_alerts.push(alerts::Alert {
        text: String::new(),
        image: "bulk-missing.png".into(),
        video: String::new(),
        sound: String::new(),
        position: None,
        duration_ms: 500,
    });
    let err = alerts::validate_media(&db, &bulk_alerts).await.unwrap_err();
    assert!(
        err.to_string()
            .contains("Missing or incorrect media type: bulk-missing.png")
    );
}

#[tokio::test]
async fn alert_queue_suppresses_restricted_media_against_playing_and_waiting_and_reflects_policy_changes()
 {
    let (db, _) = database().await;
    alerts::upload(&db, "a.gif".into(), b"GIF89aa")
        .await
        .unwrap();
    alerts::upload(&db, "b.gif".into(), b"GIF89ab")
        .await
        .unwrap();
    alerts::upload(&db, "c.gif".into(), b"GIF89ac")
        .await
        .unwrap();
    alerts::set_allow_repeats(&db, "a.gif", false)
        .await
        .unwrap();
    alerts::set_allow_repeats(&db, "b.gif", false)
        .await
        .unwrap();
    alerts::set_allow_repeats(&db, "c.gif", false)
        .await
        .unwrap();

    let make_alert = |text: &str, image: &str| alerts::Alert {
        text: text.into(),
        image: image.into(),
        video: String::new(),
        sound: String::new(),
        position: None,
        duration_ms: 250,
    };

    let queue = alerts::AlertQueue::new(db.clone());
    let mut rx = queue.subscribe();

    // First alert starts playing immediately.
    assert_eq!(
        queue
            .enqueue(vec![make_alert("play-a", "a.gif")])
            .await
            .unwrap(),
        1
    );
    assert_eq!(rx.recv().await.unwrap().text, "play-a");

    // Second alert with distinct media enters the waiting queue.
    assert_eq!(
        queue
            .enqueue(vec![make_alert("wait-b", "b.gif")])
            .await
            .unwrap(),
        1
    );

    // Duplicate of playing media is suppressed.
    assert_eq!(
        queue
            .enqueue(vec![make_alert("dup-a", "a.gif")])
            .await
            .unwrap(),
        0
    );

    // Duplicate of waiting media is suppressed.
    assert_eq!(
        queue
            .enqueue(vec![make_alert("dup-b", "b.gif")])
            .await
            .unwrap(),
        0
    );

    // Duplicate within the same batch is also suppressed against the newly queued waiting alert.
    assert_eq!(
        queue
            .enqueue(vec![
                make_alert("wait-c-1", "c.gif"),
                make_alert("wait-c-2", "c.gif"),
            ])
            .await
            .unwrap(),
        1
    );

    // Allowing repeats on b.gif lets a new b.gif alert enqueue while wait-b is still waiting.
    alerts::set_allow_repeats(&db, "b.gif", true).await.unwrap();
    assert_eq!(
        queue
            .enqueue(vec![make_alert("allow-b", "b.gif")])
            .await
            .unwrap(),
        1
    );

    // Disallowing repeats again suppresses subsequent b.gif alerts against the waiting ones.
    alerts::set_allow_repeats(&db, "b.gif", false)
        .await
        .unwrap();
    assert_eq!(
        queue
            .enqueue(vec![make_alert("suppress-b-again", "b.gif")])
            .await
            .unwrap(),
        0
    );

    // Drain the queued alerts and confirm only the accepted ones play in order.
    let expected = ["wait-b", "wait-c-1", "allow-b"];
    for title in expected {
        let received = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received.text, title);
    }
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn media_etag_metadata_lifecycle_and_legacy_backfill() {
    let (db, _dir) = database().await;

    // Missing and invalid names fail metadata lookup.
    assert!(alerts::get_etag(&db, "missing.gif").await.is_err());
    assert!(alerts::get_etag(&db, "../bad.gif").await.is_err());

    // Upload populates stored ETag matching the computed digest.
    alerts::upload(&db, "clip.gif".into(), b"GIF89aversion1")
        .await
        .unwrap();
    let media = alerts::get(&db, "clip.gif").await.unwrap();
    let expected_v1 = alerts::compute_etag(&media.content_type, &media.data);
    assert_eq!(media.etag, expected_v1);
    assert_eq!(alerts::etag(&media), expected_v1);
    assert_eq!(
        alerts::get_etag(&db, "clip.gif").await.unwrap(),
        Some(expected_v1.clone())
    );

    // Verify SQLite uses the covering index for metadata lookups without touching the table row.
    let plan = toasty::sql::query(
        "EXPLAIN QUERY PLAN SELECT etag FROM automation_media INDEXED BY index_automation_media_name_etag WHERE name = ?1 LIMIT 1",
    )
    .bind("clip.gif")
    .exec(&mut db.clone())
    .await
    .unwrap();
    let plan_text = format!("{plan:?}");
    assert!(
        plan_text.contains("COVERING INDEX index_automation_media_name_etag"),
        "expected covering index plan, got: {plan_text}"
    );

    // Replacement via import updates stored ETags and removes unimported entries.
    use base64::{Engine, engine::general_purpose::STANDARD};
    let imported = alerts::validate_import(vec![alerts::ExportedMedia {
        name: "clip.gif".into(),
        content_type: "image/gif".into(),
        data: STANDARD.encode(b"GIF89aversion2"),
        allow_repeats: false,
    }])
    .await
    .unwrap();
    alerts::replace_all_validated(&db, imported).await.unwrap();
    let media_v2 = alerts::get(&db, "clip.gif").await.unwrap();
    let expected_v2 = alerts::compute_etag(&media_v2.content_type, &media_v2.data);
    assert_ne!(expected_v2, expected_v1);
    assert_eq!(media_v2.etag, expected_v2);
    assert_eq!(
        alerts::get_etag(&db, "clip.gif").await.unwrap(),
        Some(expected_v2)
    );

    // Deletion removes metadata.
    alerts::delete(&db, "clip.gif").await.unwrap();
    assert!(alerts::get_etag(&db, "clip.gif").await.is_err());

    // Legacy row with empty ETag returns None from metadata lookup and backfills on resolve_etag.
    let legacy_data = STANDARD.encode(b"GIF89alegacy");
    toasty::sql::statement(
        "INSERT INTO automation_media (name, content_type, data, allow_repeats, etag) VALUES ('legacy.gif', 'image/gif', ?1, 1, '')",
    )
    .bind(legacy_data.as_str())
    .exec(&mut db.clone())
    .await
    .unwrap();
    assert_eq!(alerts::get_etag(&db, "legacy.gif").await.unwrap(), None);

    let legacy_media = alerts::get(&db, "legacy.gif").await.unwrap();
    let resolved = alerts::resolve_etag(&db, &legacy_media).await;
    assert_eq!(resolved, alerts::compute_etag("image/gif", &legacy_data));
    assert_eq!(
        alerts::get_etag(&db, "legacy.gif").await.unwrap(),
        Some(resolved)
    );
}
