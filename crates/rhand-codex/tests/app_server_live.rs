//! Free live test of the held codex driver against the real `codex app-server` (no model spend):
//! an empty `CODEX_HOME` has no login, so every model call is a 401 that codex retries for
//! ~14 s per turn (free probe, fixtures/codex/app-server-free-unauth-typed-error.wire.jsonl).
//! That retry window is a real active turn, which is enough to prove steer and restart
//! mechanics, typed errors, and where a non-ephemeral rollout lands (mailbox DESIGN §3.3
//! "Sessions" row). Runs only with `RHAND_LIVE=1`, like every native-CLI test.

use rhand_codex::sessions::CodexSessions;
use rhand_codex::{Codex, BILLING_SENSITIVE_ENV};
use rhand_core::*;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

fn require_live(row: &str) {
    assert!(
        std::env::var("RHAND_LIVE").as_deref() == Ok("1"),
        "{row} is a live test: run with RHAND_LIVE=1 cargo test --workspace -- --ignored {row}. paid_ spends real model calls; free_ needs real CLIs/native stores."
    );
}

#[test]
#[ignore = "live: RHAND_LIVE=1 + real CLIs; see crates/rhand-cli/tests/e2e_live.rs header"]
fn free_codex_app_server_steer_restart_unauth_and_rollout() {
    require_live("free_codex_app_server_steer_restart_unauth_and_rollout");
    let binary = std::env::var("RHAND_CODEX_BIN").unwrap_or_else(|_| "codex".into());
    let home = tempfile::tempdir().unwrap(); // empty: no login, so no model call can succeed
    let cwd = tempfile::tempdir().unwrap(); // not a git work tree
    let req = RunRequest {
        prompt: "hello".into(),
        harness: "codex".into(),
        mailbox: true,
        perms: Perms::ReadOnly,
        cwd: Some(cwd.path().into()),
        extra_args: vec!["--skip-git-repo-check".into()],
        ..Default::default()
    };
    let ctx = LaunchContext {
        binary: binary.clone().into(),
        run_dir: "/runs/01LIVE".into(),
    };
    let spec = Codex.held_command(&req, &ctx).unwrap();
    let mut s = Codex.held_session(&req, &ctx).unwrap();
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args)
        .current_dir(cwd.path())
        .env("CODEX_HOME", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for k in BILLING_SENSITIVE_ENV.iter().chain(
        spec.env_unset
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .iter(),
    ) {
        cmd.env_remove(k);
    }
    let mut child = cmd
        .spawn()
        .unwrap_or_else(|e| panic!("install codex or set RHAND_CODEX_BIN: {e}"));
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        for l in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(l).is_err() {
                break;
            }
        }
    });
    let write = |stdin: &mut std::process::ChildStdin, st: &Step| {
        for w in &st.writes {
            writeln!(stdin, "{w}").unwrap();
        }
        stdin.flush().unwrap();
    };
    let st = s.open();
    write(&mut stdin, &st);
    let (m1, m2) = (
        "0192f3c4-0000-7000-8000-00000000aa01",
        "0192f3c4-0000-7000-8000-00000000aa02",
    );
    let mut events = Vec::new();
    let mut receipts: Vec<Receipt> = Vec::new();
    let (mut steered, mut restarted) = (false, false);
    let deadline = Instant::now() + Duration::from_secs(120);
    while Instant::now() < deadline {
        let Ok(l) = rx.recv_timeout(Duration::from_millis(500)) else {
            continue;
        };
        let st = s.on_stdout(&l);
        write(&mut stdin, &st);
        let retry = st
            .events
            .iter()
            .any(|e| matches!(e, EventKind::Retry { .. }));
        events.extend(st.events);
        receipts.extend(st.receipts);
        let consumed = |id: &str| {
            receipts
                .iter()
                .any(|r| r.id == id && r.kind == ReceiptKind::Consumed)
        };
        if retry && !steered {
            steered = true;
            let st = s
                .deliver(&Delivery {
                    id: m1.into(),
                    text: "steered text M1".into(),
                    mode: DeliveryMode::Steer,
                })
                .unwrap();
            write(&mut stdin, &st);
        } else if retry && steered && !restarted && consumed(m1) {
            restarted = true;
            let st = s
                .deliver(&Delivery {
                    id: m2.into(),
                    text: "restart text M2".into(),
                    mode: DeliveryMode::Restart,
                })
                .unwrap();
            write(&mut stdin, &st);
        }
        if restarted && s.phase() == Phase::Idle {
            break;
        }
    }
    assert_eq!(s.phase(), Phase::Idle, "events: {events:?}");
    let st = s.close();
    assert!(st.close_input);
    drop(stdin);
    let status = child.wait().unwrap();
    let out = s.finish(&ExitInfo {
        code: status.code(),
        ..Default::default()
    });
    let has = |id: &str, k: ReceiptKind| receipts.iter().any(|r| r.id == id && r.kind == k);
    assert!(
        has(m1, ReceiptKind::Delivered) && has(m1, ReceiptKind::Consumed),
        "{receipts:?}"
    );
    assert!(
        has(m2, ReceiptKind::Delivered) && has(m2, ReceiptKind::Consumed),
        "{receipts:?}"
    );
    assert!(events
        .iter()
        .any(|e| matches!(e, EventKind::Notice { text } if text.contains("interrupted by rhand"))));
    // Judged on the restart turn, which also hit the 401: typed auth, from codexErrorInfo.
    assert_eq!(out.status, Status::Failed);
    let f = out.failure.clone().unwrap();
    assert_eq!(f.class, FailureClass::Auth, "{f:?}");
    assert!(
        f.native_code.as_deref().unwrap_or("").contains("401"),
        "{f:?}"
    );
    assert_eq!(status.code(), Some(0), "app-server exits 0 on EOF");
    // Check that the non-ephemeral rollout lands where CodexSessions reads it.
    let thread = out.native_session_id.clone().unwrap();
    let reader = CodexSessions::new(home.path().join("sessions"));
    let sref = reader
        .find(&thread)
        .unwrap()
        .expect("rollout under $CODEX_HOME/sessions");
    let t = reader.read(&sref).unwrap();
    let users: Vec<String> = t
        .events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::UserMessage { text } => Some(text.clone()),
            _ => None,
        })
        .collect();
    for want in ["hello", "steered text M1", "restart text M2"] {
        assert!(users.iter().any(|u| u == want), "{want} not in {users:?}");
    }
    assert_eq!(t.stats.malformed, 0);
}
