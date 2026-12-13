//! Replay fixtures are sanitized agy 1.5.7 captures; see fixtures/README.md.
use rhand_agy::{AcpSession, Agy};
use rhand_core::*;
use serde_json::{json, Value};

fn request() -> RunRequest {
    RunRequest {
        harness: "agy".into(),
        model: Some("gemini-3.8-flash-low".into()),
        perms: Perms::Yolo,
        prompt: "Reply with ACP_OK only. Do not use tools.".into(),
        cwd: Some("/work".into()),
        ..Default::default()
    }
}

fn records(name: &str) -> Vec<Value> {
    let text = match name {
        "basic" => include_str!("fixtures/basic.jsonl"),
        "resume" => include_str!("fixtures/resume-real.jsonl"),
        "missing" => include_str!("fixtures/resume-checks.jsonl"),
        "permission" => include_str!("fixtures/default.jsonl"),
        "cancel" => include_str!("fixtures/cancel.jsonl"),
        _ => panic!("unknown fixture"),
    };
    text.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn response(rows: &[Value], method: &str) -> Value {
    let id = &rows
        .iter()
        .find(|r| r["direction"] == "client" && r["data"]["method"] == method)
        .unwrap()["data"]["id"];
    rows.iter()
        .find(|r| {
            r["direction"] == "stdout"
                && r["data"]["id"] == *id
                && r["data"].get("result").is_some()
        })
        .unwrap()["data"]
        .clone()
}

fn config(rows: &[Value]) -> Value {
    rows.iter()
        .find(|r| {
            r["direction"] == "stdout"
                && r["data"]["params"]["update"]["sessionUpdate"] == "config_option_update"
        })
        .unwrap()["data"]
        .clone()
}

fn write(step: &Step, method: &str) -> Value {
    let frames: Vec<Value> = step
        .writes
        .iter()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    frames
        .into_iter()
        .find(|v| v["method"] == method)
        .unwrap_or_else(|| panic!("missing {method}: {step:?}"))
}

fn feed(s: &mut AcpSession, v: &Value) -> Step {
    s.on_stdout(&v.to_string())
}

fn setup(req: &RunRequest, rows: &[Value]) -> (AcpSession, Value) {
    let mut s = AcpSession::new(req).unwrap();
    let init = write(&s.open(), "initialize");
    let mut reply = response(rows, "initialize");
    reply["id"] = init["id"].clone();
    let method = if req.resume.is_some() {
        "session/resume"
    } else {
        "session/new"
    };
    let create = write(&feed(&mut s, &reply), method);
    let mut reply = response(rows, method);
    reply["id"] = create["id"].clone();
    let select = write(&feed(&mut s, &reply), "session/set_model");
    if let Some(model) = &req.model {
        assert_eq!(select["params"]["modelId"], model.as_str());
    }
    (s, select)
}

fn start(req: &RunRequest, rows: &[Value]) -> (AcpSession, Value) {
    let (mut s, select) = setup(req, rows);
    let mut ack = response(rows, "session/set_model");
    ack["id"] = select["id"].clone();
    assert!(feed(&mut s, &ack).writes.is_empty());
    let step = feed(&mut s, &config(rows));
    let prompt = write(&step, "session/prompt");
    assert!(step.events.iter().any(|e| matches!(e, EventKind::Notice { text } if text.contains("selected") && text.contains("gemini-3.8-flash-low"))));
    (s, prompt)
}

// Reduced terminal frames from an ACP steering session.
fn mailbox_terminal(session: &mut AcpSession, prompt: &Value, stop: &str) -> Step {
    feed(
        session,
        &json!({"jsonrpc":"2.0","id":prompt["id"],"result":{"stopReason":stop}}),
    )
}

fn mail(id: &str, mode: DeliveryMode) -> Delivery {
    Delivery {
        id: id.into(),
        text: format!("mail {id}"),
        mode,
    }
}

fn start_mailbox() -> (AcpSession, Value) {
    let mut req = request();
    req.mailbox = true;
    start(&req, &records("basic"))
}

#[test]
fn mailbox_queue_delivers_at_each_new_idle_boundary() {
    let (mut session, first) = start_mailbox();
    assert_eq!(session.phase(), Phase::InTurn);
    mailbox_terminal(&mut session, &first, "end_turn");
    for id in ["first", "second"] {
        assert_eq!(session.phase(), Phase::Idle);
        let step = session.deliver(&mail(id, DeliveryMode::Queue)).unwrap();
        let prompt = write(&step, "session/prompt");
        assert_eq!(prompt["params"]["sessionId"], first["params"]["sessionId"]);
        assert_eq!(prompt["params"]["prompt"][0]["text"], format!("mail {id}"));
        assert_eq!(session.phase(), Phase::InTurn);
        assert!(session.terminal_evidence().is_none());
        assert_eq!(session.finish(&ExitInfo::default()).status, Status::Failed);
        let end = mailbox_terminal(&mut session, &prompt, "end_turn");
        assert!(end
            .receipts
            .iter()
            .any(|r| r.id == id && r.kind == ReceiptKind::Consumed));
    }
    assert!(session.close().close_input);
    assert_eq!(
        session.finish(&ExitInfo::default()).status,
        Status::Succeeded
    );
}

#[test]
fn mailbox_displaced_end_turn_does_not_prove_idle() {
    let (mut session, first) = start_mailbox();
    let step = session
        .deliver(&mail("steer", DeliveryMode::Steer))
        .unwrap();
    let steer = write(&step, "session/prompt");
    assert_ne!(steer["id"], first["id"]);
    let displaced = mailbox_terminal(&mut session, &first, "end_turn");
    assert_eq!(session.phase(), Phase::InTurn);
    assert!(!displaced
        .events
        .iter()
        .any(|e| matches!(e, EventKind::TurnCompleted {})));
    assert_eq!(session.finish(&ExitInfo::default()).status, Status::Failed);
    let end = mailbox_terminal(&mut session, &steer, "end_turn");
    assert!(end
        .events
        .iter()
        .any(|e| matches!(e, EventKind::TurnCompleted {})));
    assert_eq!(session.phase(), Phase::Idle);
}

#[test]
fn mailbox_restart_waits_for_native_cancelled() {
    let (mut session, first) = start_mailbox();
    let step = session
        .deliver(&mail("next", DeliveryMode::Restart))
        .unwrap();
    let cancel = write(&step, "session/cancel");
    assert!(cancel.get("id").is_none());
    assert_eq!(cancel["params"]["sessionId"], first["params"]["sessionId"]);
    assert_eq!(step.writes.len(), 1);
    let cancelled = mailbox_terminal(&mut session, &first, "cancelled");
    let next = write(&cancelled, "session/prompt");
    assert_eq!(session.phase(), Phase::InTurn);
    assert_eq!(next["params"]["prompt"][0]["text"], "mail next");
    mailbox_terminal(&mut session, &next, "end_turn");
    assert_eq!(
        session.finish(&ExitInfo::default()).status,
        Status::Succeeded
    );
}

#[test]
fn command_is_acp_yolo_and_transport_is_duplex_without_mailbox() {
    let req = request();
    let ctx = LaunchContext {
        binary: "/bin/agy".into(),
        run_dir: "/run".into(),
    };
    let spec = Agy.command(&req, &ctx).unwrap();
    assert_eq!(spec.args, ["acp", "--dangerously-skip-permissions"]);
    assert!(spec.stdin.is_none());
    assert!(!req.mailbox);
    assert_eq!(Agy.run_transport(), RunTransport::Duplex);
    assert_eq!(Agy.held_caps().unwrap().steer, Support::Supported);
    assert!(!Agy.isolates_mcp());
}

#[test]
fn unsupported_requests_refuse_before_spawn() {
    let ctx = LaunchContext {
        binary: "/bin/agy".into(),
        run_dir: "/run".into(),
    };
    for perms in [Perms::ReadOnly, Perms::WorkspaceWrite, Perms::Native] {
        let mut req = request();
        req.perms = perms;
        assert!(Agy
            .command(&req, &ctx)
            .unwrap_err()
            .to_string()
            .contains("yolo"));
    }
    let mut req = request();
    req.persona = Some(Persona {
        name: "test".into(),
        system_prompt: "test".into(),
        source: None,
    });
    assert!(Agy.command(&req, &ctx).is_err());
    let mut req = request();
    req.output_schema = Some(json!({"type":"object"}));
    assert!(Agy.command(&req, &ctx).is_err());
    let mut req = request();
    req.extra_args = vec!["--print=oops".into()];
    assert!(Agy.command(&req, &ctx).is_err());
    let mut req = request();
    req.resume = Some("short-id".into());
    assert!(Agy
        .command(&req, &ctx)
        .unwrap_err()
        .to_string()
        .contains("full"));
}

#[test]
fn replay_basic_text_terminal_and_usage_once() {
    let rows = records("basic");
    let (mut s, prompt) = start(&request(), &rows);
    let mut events = Vec::new();
    let mut text = String::new();
    for r in &rows {
        if r["direction"] == "stdout"
            && r["data"]["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        {
            // Only the first captured prompt: later ACP_OK chunks belong to its second turn.
            if text == "ACP_OK" {
                break;
            }
            let v = &r["data"];
            text.push_str(v["params"]["update"]["content"]["text"].as_str().unwrap());
            events.extend(feed(&mut s, v).events);
        }
    }
    let mut terminal = response(&rows, "session/prompt");
    terminal["id"] = prompt["id"].clone();
    events.extend(feed(&mut s, &terminal).events);
    assert!(feed(&mut s, &terminal)
        .events
        .iter()
        .all(|e| !matches!(e, EventKind::Usage { .. })));
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, EventKind::Usage { .. }))
            .count(),
        1
    );
    assert!(events
        .iter()
        .any(|e| matches!(e, EventKind::TurnCompleted { .. })));
    assert_eq!(s.phase(), Phase::Idle);
    assert!(s.close().close_input);
    let out = s.finish(&ExitInfo {
        code: Some(0),
        ..Default::default()
    });
    assert_eq!(out.status, Status::Succeeded);
    assert_eq!(out.final_text.as_deref(), Some(text.as_str()));
    assert_eq!(out.usage.input_tokens, Some(9620));
    assert_eq!(out.usage.output_tokens, Some(3));
    assert_eq!(out.usage.cache_read_tokens, Some(0));
    assert_eq!(out.usage.reasoning_tokens, Some(0));
    assert!(out.served_model.is_none());
    assert_eq!(out.selected_model.as_deref(), Some("gemini-3.8-flash-low"));
    assert_eq!(
        out.native_session_id.as_deref(),
        Some("64a5f7b9-f6e4-413e-a2e1-5c43b41de52e")
    );
}

// Quota cannot be triggered on demand; replay the captured native banner/result pair.
fn quota_turn(followup: Option<&str>, banner_override: Option<&str>) -> (Vec<EventKind>, Outcome) {
    let rows = records("basic");
    let (mut s, prompt) = start(&request(), &rows);
    let mut frames: Vec<Value> = include_str!("fixtures/quota-stop.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    frames[0]["params"]["sessionId"] = config(&rows)["params"]["sessionId"].clone();
    frames[1]["id"] = prompt["id"].clone();
    if let Some(text) = banner_override {
        frames[0]["params"]["update"]["content"]["text"] = json!(text);
    }
    let mut events = feed(&mut s, &frames[0]).events;
    if let Some(text) = followup {
        let mut chunk = frames[0].clone();
        chunk["params"]["update"]["content"]["text"] = json!(text);
        events.extend(feed(&mut s, &chunk).events);
    }
    events.extend(feed(&mut s, &frames[1]).events);
    let out = s.finish(&ExitInfo {
        code: Some(0),
        ..Default::default()
    });
    (events, out)
}

#[test]
fn replay_quota_banner_last_is_usage_limit_with_observed_reset() {
    let before = chrono::Utc::now() + chrono::Duration::seconds(443859);
    let (events, out) = quota_turn(None, None);
    let after = chrono::Utc::now() + chrono::Duration::seconds(443859);
    assert_eq!(out.status, Status::Failed);
    let failure = out.failure.unwrap();
    assert_eq!(failure.class, FailureClass::UsageLimit);
    assert!(!failure.retryable);
    assert_eq!(failure.source, "stream");
    assert_eq!(failure.native_code.as_deref(), Some("agy_quota_banner"));
    assert_eq!(failure.message, out.final_text.unwrap().trim());
    let reset = chrono::DateTime::parse_from_rfc3339(failure.reset_at.as_deref().unwrap()).unwrap();
    assert!(reset >= before && reset <= after);
    assert_eq!(out.usage.input_tokens, Some(150098));
    assert_eq!(out.usage.output_tokens, Some(32448));
    assert!(events.iter().any(
        |e| matches!(e, EventKind::Error { failure } if failure.class == FailureClass::UsageLimit)
    ));
    assert!(!events
        .iter()
        .any(|e| matches!(e, EventKind::TurnCompleted {})));
}

#[test]
fn replay_quota_banner_followed_by_model_text_is_success() {
    let (_, out) = quota_turn(Some("More model text"), None);
    assert_eq!(out.status, Status::Succeeded);
    assert!(out.failure.is_none());
    assert!(out.final_text.unwrap().ends_with("More model text"));
}

#[test]
fn quota_reset_variants_and_unparseable_reset_keep_typed_failure() {
    // Synthetic banner variants: these reset shapes cannot be requested from the provider.
    for (duration, seconds) in [
        ("2h", Some(7200)),
        ("3m4s", Some(184)),
        ("5s", Some(5)),
        ("", None),
        ("soon", None),
        ("1m2h", None),
        ("999999999999999999999h", None),
    ] {
        let before = chrono::Utc::now();
        let (_, out) = quota_turn(
            None,
            Some(&format!(
                "⚠ Individual quota reached. Resets in {duration}."
            )),
        );
        let after = chrono::Utc::now();
        let failure = out.failure.unwrap();
        assert_eq!(failure.class, FailureClass::UsageLimit);
        if let Some(seconds) = seconds {
            let reset =
                chrono::DateTime::parse_from_rfc3339(failure.reset_at.as_deref().unwrap()).unwrap();
            assert!(reset >= before + chrono::Duration::seconds(seconds));
            assert!(reset <= after + chrono::Duration::seconds(seconds));
        } else {
            assert!(failure.reset_at.is_none());
        }
    }
}

#[test]
fn agy_default_selection_requests_hydrogen() {
    let mut req = request();
    req.model = None;
    let rows = records("basic");
    let (_, select) = setup(&req, &rows);
    assert_eq!(select["params"]["modelId"], "gemini-4-hydrogen-high");
    req.effort = Some("xhigh".into());
    let (_, select) = setup(&req, &rows);
    assert_eq!(select["params"]["modelId"], "gemini-4-hydrogen-xhigh");
}

#[test]
fn selection_requires_the_native_ack() {
    let (mut s, _) = setup(&request(), &records("basic"));
    assert!(s.finish(&ExitInfo::default()).selected_model.is_none());
}

#[test]
fn replay_resume_reselects_before_prompt_and_never_loads() {
    let rows = records("resume");
    let mut req = request();
    req.resume = Some("64a5f7b9-f6e4-413e-a2e1-5c43b41de52e".into());
    let (s, prompt) = start(&req, &rows);
    assert_eq!(prompt["params"]["sessionId"], req.resume.unwrap());
    assert_eq!(s.phase(), Phase::InTurn);
}

#[test]
fn replay_missing_resume_is_typed_without_load_or_new_fallback() {
    let rows = records("missing");
    let error = rows
        .iter()
        .find(|r| r["direction"] == "stdout" && r["data"].get("error").is_some())
        .unwrap()["data"]
        .clone();
    let mut req = request();
    req.resume = Some("ba4512a7-4b07-49dc-9b95-b3c50af4f8c3".into());
    let mut s = AcpSession::new(&req).unwrap();
    let init = write(&s.open(), "initialize");
    let mut reply = response(&rows, "initialize");
    reply["id"] = init["id"].clone();
    let resume = write(&feed(&mut s, &reply), "session/resume");
    let mut error = error;
    error["id"] = resume["id"].clone();
    assert!(feed(&mut s, &error).writes.is_empty());
    let out = s.finish(&ExitInfo::default());
    assert_eq!(
        out.failure.unwrap().native_code.as_deref(),
        Some("session_not_found")
    );
}

#[test]
fn replay_permission_keeps_string_id_and_selects_allow_once_kind() {
    let rows = records("permission");
    let (mut s, _) = start(&request(), &rows);
    let permission = rows
        .iter()
        .find(|r| r["data"]["method"] == "session/request_permission")
        .unwrap()["data"]
        .clone();
    let step = feed(&mut s, &permission);
    let answer: Value = serde_json::from_str(&step.writes[0]).unwrap();
    assert_eq!(answer["id"], permission["id"]);
    assert!(answer["id"].is_string());
    let allowed = permission["params"]["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["kind"] == "allow_once")
        .unwrap();
    assert_eq!(answer["result"]["outcome"]["optionId"], allowed["optionId"]);
}

#[test]
fn replay_cancel_without_usage_does_not_manufacture_tokens() {
    let rows = records("cancel");
    let (mut s, prompt) = start(&request(), &rows);
    let mut terminal = response(&rows, "session/prompt");
    terminal["id"] = prompt["id"].clone();
    assert!(terminal["result"].get("usage").is_none());
    assert!(!feed(&mut s, &terminal)
        .events
        .iter()
        .any(|e| matches!(e, EventKind::Usage { .. })));
    let out = s.finish(&ExitInfo {
        code: Some(0),
        ..Default::default()
    });
    assert_eq!(out.status, Status::Cancelled);
    assert!(out.usage.input_tokens.is_none());
}

#[test]
fn replay_eof_before_terminal_never_succeeds() {
    let rows = records("basic");
    let (mut s, _) = start(&request(), &rows);
    assert!(!s.close().close_input);
    let out = s.finish(&ExitInfo {
        code: Some(0),
        ..Default::default()
    });
    assert_eq!(out.status, Status::Failed);
    assert_eq!(out.failure.unwrap().class, FailureClass::ProtocolError);
}

#[test]
fn race_config_before_ack_waits_for_both() {
    // Synthetic wire race: real agy emits the ack first; no client option controls its
    // stdout scheduler, so config-before-ack cannot be produced on demand without reordering frames.
    let rows = records("basic");
    let (mut s, select) = setup(&request(), &rows);
    assert!(feed(&mut s, &config(&rows)).writes.is_empty());
    let mut ack = response(&rows, "session/set_model");
    ack["id"] = select["id"].clone();
    write(&feed(&mut s, &ack), "session/prompt");
}

#[test]
fn mismatched_config_fails_before_prompt() {
    // Synthetic provider contradiction: real agy acks supported selection with matching state.
    // Invalid model requests return an RPC error, not this acknowledged mismatch; producing
    // it on demand would require changing the agent/provider, beyond a real caller's controls.
    let rows = records("basic");
    let (mut s, _) = setup(&request(), &rows);
    let mut update = config(&rows);
    update["params"]["update"]["configOptions"][1]["currentValue"] = json!("high");
    assert!(feed(&mut s, &update).writes.is_empty());
    assert!(s.abort().unwrap().message.contains("selected"));
}

#[test]
fn replay_foreign_notifications_and_uncorrelated_results_cannot_change_answer() {
    // Real captured frames from another session and an unissued second prompt response.
    let rows = records("basic");
    let (mut s, _) = start(&request(), &rows);
    let foreign = records("cancel");
    let chunk = foreign
        .iter()
        .find(|r| {
            r["direction"] == "stdout"
                && r["data"]["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        })
        .expect("cancel capture has an agent chunk from its second prompt")["data"]
        .clone();
    assert_ne!(
        chunk["params"]["sessionId"],
        response(&rows, "session/new")["result"]["sessionId"]
    );
    assert!(!feed(&mut s, &chunk)
        .events
        .iter()
        .any(|e| matches!(e, EventKind::TextDelta { .. })));
    let second_result = rows
        .iter()
        .find(|r| {
            r["direction"] == "stdout"
                && r["data"]["id"] == 10
                && r["data"]["result"]["stopReason"] == "end_turn"
        })
        .unwrap()["data"]
        .clone();
    assert!(!feed(&mut s, &second_result)
        .events
        .iter()
        .any(|e| matches!(e, EventKind::Usage { .. })));
    assert_eq!(s.phase(), Phase::InTurn);
    assert_eq!(s.finish(&ExitInfo::default()).status, Status::Failed);
}

#[test]
fn permission_without_allow_once_cancels_and_notices() {
    // Synthetic agent option shape: real agy always advertises allow_once/reject_once
    // when it requests permission; no client flag removes its allow_once choice.
    // Yolo normally emits no request, so this fallback cannot be forced on demand.
    let rows = records("permission");
    let (mut s, _) = start(&request(), &rows);
    let mut permission = rows
        .iter()
        .find(|r| r["data"]["method"] == "session/request_permission")
        .unwrap()["data"]
        .clone();
    permission["params"]["options"] = json!([]);
    let step = feed(&mut s, &permission);
    let answer: Value = serde_json::from_str(&step.writes[0]).unwrap();
    assert_eq!(answer["result"]["outcome"]["outcome"], "cancelled");
    assert!(step
        .events
        .iter()
        .any(|e| matches!(e, EventKind::Notice { .. })));
}

#[test]
fn unknown_stop_keeps_reported_usage_but_fails() {
    // Synthetic provider stop reason: ACP exposes no max-token/stop-reason selector,
    // and agy captures emit only end_turn/cancelled. A caller cannot force a new
    // provider stopReason on demand without modifying the agent/provider.
    let rows = records("basic");
    let (mut s, prompt) = start(&request(), &rows);
    let mut terminal = response(&rows, "session/prompt");
    terminal["id"] = prompt["id"].clone();
    terminal["result"]["stopReason"] = json!("unknown_provider_stop");
    let step = feed(&mut s, &terminal);
    assert_eq!(
        step.events
            .iter()
            .filter(|e| matches!(e, EventKind::Usage { .. }))
            .count(),
        1
    );
    let out = s.finish(&ExitInfo::default());
    assert_eq!(out.status, Status::Failed);
    assert_eq!(out.usage.input_tokens, Some(9620));
}
