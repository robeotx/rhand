//! Protocol, catalogue and argument-mapping tests against a fake Backend
//! (App methods are independent of these paths).

use rhand_config::Overrides;
use rhand_core::*;
use rhand_mcp::{serve_io, Backend, Server};
use rhand_runtime::{CancelOutcome, Lifecycle, RunHandle, RunState, WaitOutcome};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Default)]
struct Fake {
    seen: Arc<Mutex<Vec<Overrides>>>,
    /// If set, wait() returns StillRunning instead of Settled.
    never_settles: bool,
    /// Operator ceiling; `None` = the trait default (workspace-write).
    ceiling: Option<Perms>,
    /// Every request that reached `start` (i.e. every run that would have been created).
    started: Arc<Mutex<Vec<RunRequest>>>,
    /// Config-resolution warnings `resolve_with_warnings` reports.
    resolve_warnings: Vec<String>,
    can_preview: bool,
}

fn state(id: &str) -> RunState {
    RunState {
        on_settle: None,
        usage: Default::default(),
        cost: Default::default(),
        model: None,
        caller: None,
        adopted_by: None,
        adoptions: None,
        invoker: None,
        custody: None,
        context: None,
        mailbox: None,
        mail_envelope: false,
        run_id: id.into(),
        state: Lifecycle::Running,
        harness: "claude".into(),
        cwd: None,
        tags: Default::default(),
        native_session_id: None,
        invocation: None,
        pid: Some(1),
        child_pid: Some(2),
        started_at: "2026-01-01T00:00:00.000Z".into(),
        last_event_at: None,
        finished_at: None,
        status: None,
        cancel_requested: false,
        pid_start: None,
        child_start: None,
        boot_id: None,
    }
}

fn result(id: &str) -> RunResult {
    RunResult {
        context: None,
        schema: RESULT_SCHEMA.into(),
        run_id: id.into(),
        status: Status::Succeeded,
        final_text: Some("hi".into()),
        structured_output: None,
        failure: None,
        harness: HarnessInfo {
            id: "claude".into(),
            ..Default::default()
        },
        model: ModelInfo::default(),
        effort: None,
        perms: Perms::Native,
        persona: None,
        preset: None,
        route: RouteInfo::default(),
        resume_policy: None,
        native_session_id: None,
        native_session_path: None,
        evidence: None,
        invoker: None,
        parent_run_id: None,
        usage: Usage::default(),
        exit: ExitInfo::default(),
        started_at: "a".into(),
        finished_at: "b".into(),
        duration_ms: 1,
        run_dir: "/tmp/r".into(),
        warnings: vec![],
        tags: Default::default(),
    }
}

fn route_with_env(key: &str) -> Route {
    Route {
        name: "r".into(),
        env_set: [(key.to_string(), "v".to_string())].into(),
        ..Default::default()
    }
}

impl Backend for Fake {
    fn max_perms(&self) -> Perms {
        self.ceiling.unwrap_or(Perms::WorkspaceWrite)
    }
    fn resolve(&self, ov: &Overrides) -> Result<RunRequest, RhandError> {
        self.seen.lock().unwrap().push(ov.clone());
        if ov.preset.as_deref() == Some("nope") {
            return Err(RhandError::Config(
                "unknown preset 'nope'. Available: fast".into(),
            ));
        }
        // Preset "danger" resolves to yolo, to prove the ceiling is checked after preset resolution.
        let perms = if ov.preset.as_deref() == Some("danger") {
            Perms::Yolo
        } else {
            ov.perms.unwrap_or_default()
        };
        let mut req = RunRequest {
            prompt: ov.prompt.clone(),
            harness: "claude".into(),
            perms,
            preset: ov.preset.clone(),
            mailbox: ov.mailbox,
            ..Default::default()
        };
        // Presets that carry native channels the ceiling cannot verify.
        match ov.preset.as_deref() {
            Some("passthru") => {
                req.extra_args = vec!["--permission-mode".into(), "bypassPermissions".into()]
            }
            Some("redirect") => req.route = Some(route_with_env("CODEX_HOME")),
            Some("harmless-route") => req.route = Some(route_with_env("ANTHROPIC_BASE_URL")),
            Some("envy") => {
                req.env.insert("X".into(), "1".into());
            }
            _ => {}
        }
        Ok(req)
    }
    fn resolve_with_warnings(
        &self,
        ov: &Overrides,
    ) -> Result<(RunRequest, Vec<String>), RhandError> {
        Ok((self.resolve(ov)?, self.resolve_warnings.clone()))
    }
    fn start(&self, req: RunRequest) -> Result<RunHandle, RhandError> {
        self.started.lock().unwrap().push(req);
        Ok(RunHandle {
            run_id: "RUN1".into(),
            dir: "/tmp/RUN1".into(),
        })
    }
    fn prepare(
        &self,
        req: &RunRequest,
    ) -> Result<Option<rhand_runtime::admission::LaunchPlan>, RhandError> {
        Ok(self
            .can_preview
            .then(|| rhand_runtime::admission::LaunchPlan {
                request: req.clone(),
                provenance: Default::default(),
                command: None,
                binary_found: None,
                admission: rhand_runtime::admission::CheckStatus::Allowed,
                checks: vec![],
                invocation: Default::default(),
                environment: Default::default(),
                route: Default::default(),
                capabilities: Default::default(),
                warnings: vec![],
            }))
    }
    fn status(&self, id: &str) -> Result<RunState, RhandError> {
        if id == "missing" {
            return Err(RhandError::NotFound("run 'missing'".into()));
        }
        Ok(state(id))
    }
    async fn wait(&self, id: &str, _t: Option<Duration>) -> Result<WaitOutcome, RhandError> {
        if self.never_settles {
            Ok(WaitOutcome::StillRunning { state: state(id) })
        } else {
            Ok(WaitOutcome::Settled { result: result(id) })
        }
    }
    fn cancel(&self, id: &str) -> Result<CancelOutcome, RhandError> {
        Ok(CancelOutcome {
            run_id: id.into(),
            requested: true,
            outcome: "signalled".into(),
            message: None,
        })
    }
    fn result(&self, id: &str) -> Result<Option<RunResult>, RhandError> {
        Ok(if id == "RUN1" { Some(result(id)) } else { None })
    }
    fn list(&self, what: &str, _limit: usize) -> Result<Value, RhandError> {
        Ok(json!({"listed": what}))
    }
}

async fn call(s: &Server<Fake>, msg: Value) -> Value {
    s.handle(msg).await.expect("expected a response")
}

fn tool_call(name: &str, args: Value) -> Value {
    json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":name,"arguments":args}})
}

#[tokio::test]
async fn initialize_negotiates_version() {
    let s = Server::new(Fake::default());
    for (asked, expect) in [
        ("2025-03-26", "2025-03-26"),
        ("2024-11-05", "2024-11-05"),
        ("1999-01-01", "2025-06-18"),
        ("2025-06-18", "2025-06-18"),
    ] {
        let r = call(&s, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":asked}})).await;
        assert_eq!(r["result"]["protocolVersion"], expect);
        assert_eq!(r["result"]["serverInfo"]["name"], "rhand");
        assert_eq!(r["result"]["capabilities"], json!({"tools":{}}));
        assert_eq!(r["id"], 1);
    }
    // no params at all -> default version
    let r = call(&s, json!({"jsonrpc":"2.0","id":"a","method":"initialize"})).await;
    assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(r["id"], "a");
}

#[tokio::test]
async fn notifications_get_no_reply_and_ping_works() {
    let s = Server::new(Fake::default());
    assert!(s
        .handle(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
        .await
        .is_none());
    assert!(s
        .handle(json!({"jsonrpc":"2.0","id":3,"method":"notifications/cancelled","params":{}}))
        .await
        .is_none());
    let r = call(&s, json!({"jsonrpc":"2.0","id":2,"method":"ping"})).await;
    assert_eq!(r["result"], json!({}));
}

#[tokio::test]
async fn unknown_method_and_malformed_json() {
    let s = Server::new(Fake::default());
    let r = call(
        &s,
        json!({"jsonrpc":"2.0","id":9,"method":"resources/list"}),
    )
    .await;
    assert_eq!(r["error"]["code"], -32601);
    assert_eq!(r["id"], 9);
    let r = s.handle_line("{not json").await.unwrap();
    assert_eq!(r["error"]["code"], -32700);
    assert_eq!(r["id"], Value::Null);
    let r = s.handle_line("[1,2]").await.unwrap();
    assert_eq!(r["error"]["code"], -32600);
}

#[tokio::test]
async fn tools_list_has_valid_tools() {
    let s = Server::new(Fake::default());
    let r = call(&s, json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).await;
    let tools = r["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "rhand_run",
            "rhand_start",
            "rhand_call",
            "rhand_describe",
            "rhand_status",
            "rhand_adopt",
            "rhand_wait",
            "rhand_send",
            "rhand_inbox",
            "rhand_cancel",
            "rhand_result",
            "rhand_list",
            "rhand_logs",
            "rhand_sessions",
        ]
    );
    for t in tools {
        assert!(t["description"].as_str().unwrap().len() > 40);
        assert_eq!(t["inputSchema"]["type"], "object");
    }
    let run = &tools[0]["inputSchema"];
    assert_eq!(run["required"], json!(["prompt"]));
    for k in [
        "prompt",
        "preset",
        "harness",
        "model",
        "effort",
        "perms",
        "route",
        "persona",
        "cwd",
        "timeout_secs",
        "output_schema",
        "resume",
        "wait_secs",
    ] {
        assert!(run["properties"].get(k).is_some(), "rhand_run missing {k}");
    }
    assert!(tools[1]["inputSchema"]["properties"]
        .get("wait_secs")
        .is_none());
    assert_eq!(run["properties"]["wait_secs"]["default"], 600);
}

#[tokio::test]
async fn run_maps_arguments_to_overrides_and_returns_result() {
    let fake = Fake::default();
    let seen = fake.seen.clone();
    let s = Server::new(fake);
    let r = call(&s, tool_call("rhand_run", json!({
        "prompt":"do it","preset":"fast","harness":"codex","model":"m","effort":"high","perms":"read-only",
        "route":"rt","persona":"pp","cwd":"/work","timeout_secs":30,"output_schema":{"type":"object"},"resume":"sess","wait_secs":5
    }))).await;
    let res = &r["result"];
    assert_eq!(res["isError"], false);
    assert_eq!(res["structuredContent"]["schema"], RESULT_SCHEMA);
    assert_eq!(res["structuredContent"]["status"], "succeeded");
    let text: Value = serde_json::from_str(res["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(text, res["structuredContent"]);
    let ov = seen.lock().unwrap()[0].clone();
    assert_eq!(ov.prompt, "do it");
    assert_eq!(ov.preset.as_deref(), Some("fast"));
    assert_eq!(ov.harness.as_deref(), Some("codex"));
    assert_eq!(ov.model.as_deref(), Some("m"));
    assert_eq!(ov.effort.as_deref(), Some("high"));
    assert_eq!(ov.perms, Some(Perms::ReadOnly));
    assert_eq!(ov.route.as_deref(), Some("rt"));
    assert_eq!(ov.persona.as_deref(), Some("pp"));
    assert_eq!(ov.cwd, Some("/work".into()));
    assert_eq!(ov.timeout_secs, Some(30));
    assert_eq!(ov.output_schema, Some(json!({"type":"object"})));
    assert_eq!(ov.resume.as_deref(), Some("sess"));
}

#[tokio::test]
async fn run_that_does_not_settle_reports_still_running() {
    let s = Server::new(Fake {
        never_settles: true,
        ..Default::default()
    });
    let r = call(
        &s,
        tool_call("rhand_run", json!({"prompt":"x","wait_secs":0})),
    )
    .await;
    let p = &r["result"]["structuredContent"];
    assert_eq!(r["result"]["isError"], false);
    assert_eq!(p["outcome"], "still_running");
    assert_eq!(p["run_id"], "RUN1");
    assert_eq!(p["run_dir"], "/tmp/RUN1");
}

#[tokio::test]
async fn start_returns_run_id_and_dir() {
    let s = Server::new(Fake::default());
    let r = call(
        &s,
        tool_call("rhand_start", json!({"prompt":"x","perms":"read-only"})),
    )
    .await;
    assert_eq!(
        r["result"]["structuredContent"],
        json!({
            "run_id": "RUN1", "run_dir": "/tmp/RUN1",
            "ack": "rhand: run_id=RUN1 claude/- e=- perms=read-only t=none | dflt: harness(native),model(native),effort(native),t(native) | stop: rhand cancel RUN1"
        })
    );
    // wait_secs is not an rhand_start argument
    let r = call(
        &s,
        tool_call("rhand_start", json!({"prompt":"x","wait_secs":1})),
    )
    .await;
    assert_eq!(r["result"]["isError"], true);
}

#[tokio::test]
async fn mail_envelope_unsupported_backend_refuses_preview_and_start() {
    let fake = Fake {
        can_preview: true,
        ..Default::default()
    };
    let started = fake.started.clone();
    let server = Server::new(fake);
    let raw = call(
        &server,
        tool_call("rhand_describe", json!({"prompt":"x","mailbox":true})),
    )
    .await;
    assert_eq!(
        raw["result"]["structuredContent"]["admission"], "allowed",
        "{raw}"
    );
    for name in ["rhand_describe", "rhand_start"] {
        let reply = call(
            &server,
            tool_call(
                name,
                json!({"prompt":"x","mailbox":true,"mail_envelope":true}),
            ),
        )
        .await;
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        assert!(
            text_of(&reply).contains("mail_envelope is unavailable on this backend"),
            "{reply}"
        );
    }
    assert!(started.lock().unwrap().is_empty());
}

#[tokio::test]
async fn bad_arguments_are_tool_errors_that_teach() {
    let s = Server::new(Fake::default());
    let cases = [
        (json!({}), "missing required argument 'prompt'"),
        (json!({"prompt":"x","perms":"root"}), "unknown perms"),
        (
            json!({"prompt":"x","modle":"m"}),
            "unknown argument 'modle'",
        ),
        (json!({"prompt":"x","output_schema":"str"}), "output_schema"),
        (json!({"prompt":"x","timeout_secs":"soon"}), "timeout_secs"),
        (json!({"prompt":"x","preset":"nope"}), "unknown preset"),
    ];
    for (args, needle) in cases {
        let r = call(&s, tool_call("rhand_run", args)).await;
        assert_eq!(r["result"]["isError"], true, "{needle}");
        let msg = r["result"]["content"][0]["text"].as_str().unwrap();
        assert!(msg.contains(needle), "{msg:?} should contain {needle:?}");
    }
}

#[tokio::test]
async fn unknown_tool_is_protocol_error_and_unknown_run_is_tool_error() {
    let s = Server::new(Fake::default());
    let r = call(&s, tool_call("rhand_nope", json!({}))).await;
    assert_eq!(r["error"]["code"], -32602);
    let r = call(&s, tool_call("rhand_status", json!({"run_id":"missing"}))).await;
    assert_eq!(r["result"]["isError"], true);
    assert!(r["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("not found"));
}

#[tokio::test]
async fn status_wait_cancel_result_list() {
    let s = Server::new(Fake::default());
    let r = call(&s, tool_call("rhand_status", json!({"run_id":"RUN1"}))).await;
    assert_eq!(r["result"]["structuredContent"]["state"], "running");
    let r = call(&s, tool_call("rhand_wait", json!({"run_id":"RUN1"}))).await;
    assert_eq!(r["result"]["structuredContent"]["status"], "succeeded");
    let r = call(&s, tool_call("rhand_cancel", json!({"run_id":"RUN1"}))).await;
    assert_eq!(
        r["result"]["structuredContent"]["outcome"],
        "cancel_requested"
    );
    let r = call(&s, tool_call("rhand_result", json!({"run_id":"RUN1"}))).await;
    assert_eq!(r["result"]["structuredContent"]["run_id"], "RUN1");
    let r = call(&s, tool_call("rhand_result", json!({"run_id":"RUN2"}))).await;
    assert_eq!(r["result"]["structuredContent"]["outcome"], "not_settled");
    let r = call(&s, tool_call("rhand_list", json!({"what":"runs"}))).await;
    assert_eq!(r["result"]["structuredContent"], json!({"listed":"runs"}));
}

#[tokio::test]
async fn stdio_loop_is_line_delimited_and_concurrent() {
    let input = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "not json",
        "",
        r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
    ]
    .join("\n");
    let (w, mut r) = tokio::io::duplex(64 * 1024);
    serve_io(
        Fake::default(),
        tokio::io::BufReader::new(std::io::Cursor::new(input.into_bytes())),
        w,
    )
    .await
    .unwrap();
    let mut out = String::new();
    tokio::io::AsyncReadExt::read_to_string(&mut r, &mut out)
        .await
        .unwrap();
    let mut msgs: Vec<Value> = out
        .lines()
        .map(|l| serde_json::from_str(l).expect("each line is JSON"))
        .collect();
    assert_eq!(msgs.len(), 3, "{out}");
    msgs.sort_by_key(|m| m["id"].to_string());
    let ids: Vec<String> = msgs.iter().map(|m| m["id"].to_string()).collect();
    assert_eq!(ids, ["1", "2", "null"]);
}

#[tokio::test]
async fn perms_above_the_ceiling_are_refused_after_preset_resolution() {
    let s = Server::new(Fake::default());
    for (tool, args) in [
        ("rhand_run", json!({"prompt":"x","perms":"yolo"})),
        ("rhand_start", json!({"prompt":"x","perms":"yolo"})),
        ("rhand_run", json!({"prompt":"x","preset":"danger"})),
    ] {
        let r = call(&s, tool_call(tool, args.clone())).await;
        assert_eq!(r["result"]["isError"], true, "{tool} {args}");
        let msg = r["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            msg.contains("ceiling 'workspace-write'") && msg.contains("--max-perms yolo"),
            "{msg}"
        );
    }
    let r = call(
        &s,
        tool_call(
            "rhand_start",
            json!({"prompt":"x","perms":"workspace-write"}),
        ),
    )
    .await;
    assert_eq!(r["result"]["isError"], false);
}

#[tokio::test]
async fn cancel_outcome_uses_the_cli_word() {
    let s = Server::new(Fake::default());
    let r = call(&s, tool_call("rhand_cancel", json!({"run_id":"RUN1"}))).await;
    assert_eq!(
        r["result"]["structuredContent"]["outcome"],
        "cancel_requested"
    );
}

#[test]
fn failure_hint_names_the_next_step() {
    let mut r = result("R");
    assert_eq!(rhand_mcp::failure_hint(&r), None);
    r.status = Status::Failed;
    r.failure = Some(Failure::new(FailureClass::Timeout, "killed", "rhand"));
    assert!(rhand_mcp::failure_hint(&r).unwrap().contains("--timeout"));
    let mut flagged = Failure::new(FailureClass::InvalidRequest, "flagged", "stream");
    flagged.native_code = Some("content_flagged".into());
    r.failure = Some(flagged);
    let h = rhand_mcp::failure_hint(&r).unwrap();
    assert!(h.contains("safety filter") && h.contains("rephrase"), "{h}");
    // Other invalid_request failures stay hint-less.
    r.failure = Some(Failure::new(FailureClass::InvalidRequest, "bad", "stream"));
    assert_eq!(rhand_mcp::failure_hint(&r), None);
}

#[test]
fn failure_hint_overloaded_offers_another_model_and_keeps_rate_limit_wording() {
    let mut r = result("R");
    r.status = Status::Failed;
    r.failure = Some(Failure::new(
        FailureClass::Overloaded,
        "at capacity",
        "stream",
    ));
    assert_eq!(
        rhand_mcp::failure_hint(&r).as_deref(),
        Some("the provider is at capacity or overloaded: retry later, or try another model (-m; see rhand list models)")
    );
    r.failure = Some(Failure::new(
        FailureClass::RateLimit,
        "rate limit",
        "stream",
    ));
    assert_eq!(
        rhand_mcp::failure_hint(&r).as_deref(),
        Some("transient; retry after a short delay")
    );
}

#[test]
fn failure_hint_api_auth_names_the_route_key() {
    let mut r = result("R");
    r.status = Status::Failed;
    r.harness.id = "api".into();
    r.failure = Some(Failure::new(FailureClass::Auth, "401", "stream"));
    assert_eq!(
        rhand_mcp::failure_hint(&r).as_deref(),
        Some("check the API key the route sets (e.g. DEEPSEEK_API_KEY for --route deepseek; rhand list routes)")
    );
}

#[test]
fn failure_hint_native_auth_keeps_the_native_login_step() {
    let mut r = result("R");
    r.status = Status::Failed;
    r.failure = Some(Failure::new(FailureClass::Auth, "not logged in", "stream"));
    let h = rhand_mcp::failure_hint(&r).unwrap();
    assert!(h.contains("log in to claude natively"), "{h}");
}

fn fake_with_ceiling(ceiling: Perms) -> Fake {
    Fake {
        ceiling: Some(ceiling),
        ..Default::default()
    }
}

fn text_of(r: &Value) -> &str {
    r["result"]["content"][0]["text"].as_str().unwrap()
}

fn warnings_of(r: &Value) -> Vec<String> {
    r["result"]["structuredContent"]["warnings"]
        .as_array()
        .map(|a| a.iter().map(|w| w.as_str().unwrap().to_string()).collect())
        .unwrap_or_default()
}

#[tokio::test]
async fn explicit_native_below_a_yolo_ceiling_is_refused_and_launches_nothing() {
    for ceiling in [Perms::ReadOnly, Perms::WorkspaceWrite] {
        let fake = fake_with_ceiling(ceiling);
        let started = fake.started.clone();
        let s = Server::new(fake);
        for tool in ["rhand_run", "rhand_start"] {
            let r = call(&s, tool_call(tool, json!({"prompt":"x","perms":"native"}))).await;
            assert_eq!(
                r["result"]["isError"], true,
                "{tool} under {ceiling:?}: {r}"
            );
            let msg = text_of(&r);
            let word = serde_json::to_value(ceiling).unwrap();
            for needle in [
                format!("ceiling '{}'", word.as_str().unwrap()),
                "the harness's own default, which rhand cannot bound".to_string(),
                "--max-perms yolo".to_string(),
                "[mcp] max_perms = \"yolo\"".to_string(),
            ] {
                assert!(msg.contains(&needle), "missing {needle:?} in {msg}");
            }
        }
        assert!(started.lock().unwrap().is_empty(), "a run was created");
    }
}

#[tokio::test]
async fn omitted_perms_are_replaced_by_the_ceiling_with_a_warning() {
    for ceiling in [Perms::ReadOnly, Perms::WorkspaceWrite] {
        let fake = fake_with_ceiling(ceiling);
        let started = fake.started.clone();
        let s = Server::new(fake);
        let word = serde_json::to_value(ceiling).unwrap();
        let word = word.as_str().unwrap();
        for tool in ["rhand_run", "rhand_start"] {
            let r = call(&s, tool_call(tool, json!({"prompt":"x"}))).await;
            assert_eq!(r["result"]["isError"], false, "{tool}: {r}");
            let w = warnings_of(&r);
            assert!(
                w.iter()
                    .any(|m| m.contains(&format!("perms native -> {word} under the MCP ceiling"))),
                "{tool} under {ceiling:?}: {w:?}"
            );
        }
        let started = started.lock().unwrap();
        assert_eq!(started.len(), 2);
        assert!(started.iter().all(|q| q.perms == ceiling), "{started:?}");
    }
}

#[tokio::test]
async fn native_from_a_preset_is_replaced_and_a_non_native_preset_is_untouched() {
    let fake = Fake::default();
    let started = fake.started.clone();
    let s = Server::new(fake);
    // The Fake resolves any preset except "danger" to the caller's perms or native.
    let r = call(
        &s,
        tool_call("rhand_start", json!({"prompt":"x","preset":"plain"})),
    )
    .await;
    assert_eq!(r["result"]["isError"], false, "{r}");
    assert!(warnings_of(&r)
        .iter()
        .any(|m| m.contains("perms native -> workspace-write")));
    assert_eq!(started.lock().unwrap()[0].perms, Perms::WorkspaceWrite);

    // An explicit in-bounds level raises no substitution warning.
    let r = call(
        &s,
        tool_call("rhand_start", json!({"prompt":"x","perms":"read-only"})),
    )
    .await;
    assert_eq!(r["result"]["isError"], false, "{r}");
    assert!(warnings_of(&r).is_empty(), "{r}");
    assert_eq!(started.lock().unwrap()[1].perms, Perms::ReadOnly);
}

#[tokio::test]
async fn native_passes_unchanged_under_a_yolo_ceiling() {
    let fake = fake_with_ceiling(Perms::Yolo);
    let started = fake.started.clone();
    let s = Server::new(fake);
    for args in [
        json!({"prompt":"x","perms":"native"}),
        json!({"prompt":"x"}),
    ] {
        let r = call(&s, tool_call("rhand_start", args)).await;
        assert_eq!(r["result"]["isError"], false, "{r}");
        assert!(warnings_of(&r).is_empty(), "{r}");
    }
    assert!(started
        .lock()
        .unwrap()
        .iter()
        .all(|q| q.perms == Perms::Native));
}

#[tokio::test]
async fn a_native_ceiling_admits_no_run_because_native_cannot_be_bounded() {
    let fake = fake_with_ceiling(Perms::Native);
    let started = fake.started.clone();
    let s = Server::new(fake);
    for args in [
        json!({"prompt":"x"}),
        json!({"prompt":"x","perms":"native"}),
        json!({"prompt":"x","perms":"read-only"}),
    ] {
        let r = call(&s, tool_call("rhand_start", args.clone())).await;
        assert_eq!(r["result"]["isError"], true, "{args}: {r}");
        assert!(text_of(&r).contains("ceiling 'native'"), "{}", text_of(&r));
    }
    assert!(started.lock().unwrap().is_empty());
}

#[tokio::test]
async fn explicit_level_above_the_ceiling_is_still_refused_and_launches_nothing() {
    let fake = fake_with_ceiling(Perms::ReadOnly);
    let started = fake.started.clone();
    let s = Server::new(fake);
    let r = call(
        &s,
        tool_call("rhand_run", json!({"prompt":"x","perms":"workspace-write"})),
    )
    .await;
    assert_eq!(r["result"]["isError"], true, "{r}");
    assert!(text_of(&r).contains("ceiling 'read-only'"));
    assert!(started.lock().unwrap().is_empty());
}

#[test]
fn perms_description_states_the_default_and_the_native_rule() {
    let tools = rhand_mcp::tools::tool_list();
    for name in ["rhand_run", "rhand_start"] {
        let t = tools.iter().find(|t| t["name"] == name).unwrap();
        let d = t["inputSchema"]["properties"]["perms"]["description"]
            .as_str()
            .unwrap();
        for needle in ["workspace-write", "native", "rhand cannot bound", "yolo"] {
            assert!(d.contains(needle), "{name}: {needle:?} missing from {d}");
        }
    }
}

#[tokio::test]
async fn config_warnings_and_the_substitution_warning_both_reach_the_caller() {
    let s = Server::new(Fake {
        resolve_warnings: vec!["project config ignored".into()],
        ..Default::default()
    });
    for tool in ["rhand_run", "rhand_start"] {
        let r = call(&s, tool_call(tool, json!({"prompt":"x"}))).await;
        let w = warnings_of(&r);
        assert_eq!(w.len(), 2, "{tool}: {w:?}");
        assert_eq!(w[0], "project config ignored");
        assert!(w[1].starts_with("perms native -> workspace-write"), "{w:?}");
    }
}

#[tokio::test]
async fn billing_and_watchdog_arguments_map_to_overrides() {
    let fake = Fake::default();
    let seen = fake.seen.clone();
    let s = Server::new(fake);
    let r = call(
        &s,
        tool_call(
            "rhand_start",
            json!({"prompt":"x","perms":"read-only","require_billing":"subscription",
                   "first_event_timeout_secs":7,"idle_timeout_secs":9}),
        ),
    )
    .await;
    assert_eq!(r["result"]["isError"], false, "{r}");
    let ov = seen.lock().unwrap()[0].clone();
    assert_eq!(ov.require_billing, Some(Billing::Subscription));
    assert_eq!(ov.first_event_timeout_secs, Some(7));
    assert_eq!(ov.idle_timeout_secs, Some(9));
    let r = call(
        &s,
        tool_call("rhand_start", json!({"prompt":"x","idle_timeout_secs":0})),
    )
    .await;
    assert_eq!(r["result"]["isError"], true);
}

#[tokio::test]
async fn substitution_is_recorded_as_a_request_tag_and_only_then() {
    let fake = Fake::default();
    let started = fake.started.clone();
    let s = Server::new(fake);
    call(&s, tool_call("rhand_start", json!({"prompt":"x"}))).await;
    call(
        &s,
        tool_call("rhand_start", json!({"prompt":"x","perms":"read-only"})),
    )
    .await;
    let started = started.lock().unwrap();
    assert_eq!(
        started[0]
            .tags
            .get(rhand_mcp::server::SUBSTITUTION_TAG)
            .map(String::as_str),
        Some("native->workspace-write")
    );
    assert!(started[1].tags.is_empty(), "{:?}", started[1].tags);
}

#[test]
fn a_native_ceiling_is_rejected_at_startup_naming_its_source() {
    let flag = rhand_mcp::resolve_ceiling(Some(Perms::Native), Perms::Yolo)
        .unwrap_err()
        .to_string();
    assert!(
        flag.contains("--max-perms flag") && flag.contains("read-only, workspace-write"),
        "{flag}"
    );
    let cfg = rhand_mcp::resolve_ceiling(None, Perms::Native)
        .unwrap_err()
        .to_string();
    assert!(cfg.contains("[mcp] max_perms"), "{cfg}");
    // A valid flag overrides a (bad) config value; defaults pass.
    assert_eq!(
        rhand_mcp::resolve_ceiling(Some(Perms::ReadOnly), Perms::Native).unwrap(),
        Perms::ReadOnly
    );
    assert_eq!(
        rhand_mcp::resolve_ceiling(None, Perms::WorkspaceWrite).unwrap(),
        Perms::WorkspaceWrite
    );
}

#[tokio::test]
async fn native_passthrough_is_refused_below_yolo_and_launches_nothing() {
    for ceiling in [Perms::ReadOnly, Perms::WorkspaceWrite] {
        let fake = fake_with_ceiling(ceiling);
        let started = fake.started.clone();
        let s = Server::new(fake);
        for tool in ["rhand_run", "rhand_start"] {
            // a lower explicit level must not launder the preset's extra_args.
            for args in [
                json!({"prompt":"x","preset":"passthru","perms":"read-only"}),
                json!({"prompt":"x","preset":"passthru"}),
            ] {
                let r = call(&s, tool_call(tool, args.clone())).await;
                assert_eq!(r["result"]["isError"], true, "{tool} {args}: {r}");
                let msg = text_of(&r);
                assert!(!msg.contains("bypassPermissions"), "{msg}");
                for needle in [
                    "preset 'passthru'",
                    "native arguments",
                    "rhand cannot verify native arguments against the ceiling",
                    "--max-perms yolo",
                    "[mcp] max_perms = \"yolo\"",
                    "Remove them from that preset",
                ] {
                    assert!(msg.contains(needle), "missing {needle:?}: {msg}");
                }
            }
        }
        assert!(started.lock().unwrap().is_empty(), "a run was created");
    }
}

#[tokio::test]
async fn config_redirecting_route_env_and_request_env_are_refused_below_yolo() {
    let fake = Fake::default();
    let started = fake.started.clone();
    let s = Server::new(fake);
    let r = call(
        &s,
        tool_call(
            "rhand_start",
            json!({"prompt":"x","preset":"redirect","perms":"read-only"}),
        ),
    )
    .await;
    assert_eq!(r["result"]["isError"], true, "{r}");
    let msg = text_of(&r);
    assert!(
        msg.contains("route 'r'") && msg.contains("CODEX_HOME") && msg.contains("--max-perms yolo"),
        "{msg}"
    );
    let r = call(
        &s,
        tool_call(
            "rhand_start",
            json!({"prompt":"x","preset":"envy","perms":"read-only"}),
        ),
    )
    .await;
    assert_eq!(r["result"]["isError"], true, "{r}");
    assert!(text_of(&r).contains("request env"), "{}", text_of(&r));
    assert!(started.lock().unwrap().is_empty());
    // A route that only sets unrelated env (e.g. a base URL) is fine.
    let r = call(
        &s,
        tool_call(
            "rhand_start",
            json!({"prompt":"x","preset":"harmless-route","perms":"read-only"}),
        ),
    )
    .await;
    assert_eq!(r["result"]["isError"], false, "{r}");
}

#[tokio::test]
async fn under_a_yolo_ceiling_passthrough_launches_but_the_result_says_perms_is_not_the_whole_story(
) {
    let fake = fake_with_ceiling(Perms::Yolo);
    let started = fake.started.clone();
    let s = Server::new(fake);
    for tool in ["rhand_run", "rhand_start"] {
        let r = call(
            &s,
            tool_call(
                tool,
                json!({"prompt":"x","preset":"passthru","perms":"read-only"}),
            ),
        )
        .await;
        assert_eq!(r["result"]["isError"], false, "{tool}: {r}");
        let w = warnings_of(&r);
        assert!(
            w.iter().any(|m| m.contains("preset 'passthru'")
                && m.contains("--permission-mode bypassPermissions")
                && m.contains("may override perms 'read-only'")),
            "{tool}: {w:?}"
        );
    }
    {
        let started = started.lock().unwrap();
        assert_eq!(started.len(), 2);
        assert!(started.iter().all(|q| !q.extra_args.is_empty()));
    }
    let r = call(
        &s,
        tool_call("rhand_start", json!({"prompt":"x","perms":"read-only"})),
    )
    .await;
    assert!(warnings_of(&r).is_empty(), "{r}");
}
