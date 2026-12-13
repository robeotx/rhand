//! Free live: the supervisor's held branch driving the real `codex app-server` (no model
//! spend). An empty `CODEX_HOME` has no login, so every model call is a 401 that codex
//! retries (~14 s per turn in recorded probes); the route strips codex's billing-sensitive env. This
//! proves the real driver through the real supervisor: factory order, the writer, receipts
//! from the real server, the close protocol at a proved idle, EOF exit, and settle. It asserts
//! mechanics only; the run itself fails (auth), which is the honest outcome.
//! Runs only with `RHAND_LIVE=1`, like every native-CLI test.

use rhand_config::Config;
use rhand_core::*;
use rhand_runtime::mailbox::{MailFrom, MailMode, MailState, SendRequest, To};
use rhand_runtime::{execute, App, ExecOptions, RunStore};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "live: RHAND_LIVE=1 + a real codex CLI (free: no login, no model spend)"]
async fn free_codex_held_run_through_the_supervisor() {
    assert!(
        std::env::var("RHAND_LIVE").as_deref() == Ok("1"),
        "free_codex_held_run_through_the_supervisor is a live test: run with RHAND_LIVE=1 \
         cargo test -p rhand-runtime --test mailbox_live_free -- --ignored"
    );
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("codex-home"); // empty: no login
    let cwd = tmp.path().join("work"); // not a git work tree
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&cwd).unwrap();
    let mut reg = Registry::new();
    reg.register(std::sync::Arc::new(rhand_codex::Codex::new()));
    let app = App::new(
        reg,
        Config::default(),
        RunStore::at(tmp.path().join("runs")),
    );
    let req = RunRequest {
        prompt: "hello".into(),
        harness: "codex".into(),
        mailbox: true,
        perms: Perms::ReadOnly,
        // Exercise the real held transport, rather than default MCP-isolation refusal.
        allow_mcp: true,
        cwd: Some(cwd.clone()),
        extra_args: vec!["--skip-git-repo-check".into()],
        env: [("CODEX_HOME".to_string(), home.to_str().unwrap().to_string())].into(),
        route: Some(Route {
            name: "free-unauth".into(),
            env_unset: rhand_codex::BILLING_SENSITIVE_ENV
                .iter()
                .map(|s| s.to_string())
                .collect(),
            ..Default::default()
        }),
        timeout_secs: Some(120),
        ..Default::default()
    };
    let handle = app.prepare_detached(&req).unwrap();
    let send = |text: &str, mode| {
        app.send(
            &handle.run_id,
            &SendRequest {
                to: To::Agent,
                text: text.into(),
                mode,
                key: None,
                from: MailFrom::default(),
            },
            None,
        )
        .unwrap()
        .message
    };
    let s = send("steer me", MailMode::Auto);
    let q = send("queued", MailMode::Queue);
    let h = app.registry.get("codex").unwrap();
    let hd = handle.clone();
    // The in-memory request: request.json holds env values redacted (secrets never touch disk).
    let rq = req.clone();
    let r =
        tokio::spawn(async move { execute(h, &hd, &rq, ExecOptions::default()).await.unwrap() })
            .await
            .unwrap();
    eprintln!("result: {:?} {:?} {:?}", r.status, r.failure, r.warnings);
    let view = app.inbox(&handle.run_id).unwrap();
    let state = |id: &str| view.messages.iter().find(|m| m.id == id).unwrap().state;
    assert_eq!(state(&s.id), MailState::Consumed, "{view:?}");
    assert_eq!(state(&q.id), MailState::Consumed, "{view:?}");
    assert!(view.closed);
    assert_eq!(
        r.tags.get("rhand_mailbox").map(String::as_str),
        Some("codex-app-server")
    );
    assert_ne!(
        r.status,
        Status::Succeeded,
        "no login: the last turn cannot succeed"
    );
    assert_eq!(
        r.exit.code,
        Some(0),
        "codex app-server exits 0 on EOF: {r:?}"
    );
    let intents = std::fs::read_to_string(handle.stdin_native_path()).unwrap();
    for id in [&s.id, &q.id] {
        assert!(intents.contains(&format!("\"clientUserMessageId\":\"{id}\"")));
    }
    let mail = std::fs::read_to_string(handle.mail_path()).unwrap();
    assert_eq!(
        mail.lines().last().map(|l| l.contains("\"op\":\"close\"")),
        Some(true)
    );
}
