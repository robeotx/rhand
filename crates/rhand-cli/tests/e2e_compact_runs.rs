//! Real binary, local shell processes and isolated run files; no models, replays or mocks.
mod common;

use common::TestEnv;
use serde_json::Value;
use std::process::Output;

const CALLER_KEYS: &[&str] = &[
    "CLAUDE_CODE_SESSION_ID",
    "CODEX_SESSION_ID",
    "CODEX_THREAD_ID",
    "MUSE_SESSION_ID",
    "MUSE_THREAD_ID",
];

fn env() -> TestEnv {
    let mut env = TestEnv::new();
    env.with_config("[harnesses.shell]\nbin='/bin/sh'\nargs=['-c', '{prompt}']\nprompt='arg'\noutput='text'\nsuccess='exit_code'\n");
    env
}

fn command(env: &TestEnv, args: &[&str], caller: Option<(&str, &str)>) -> Output {
    let mut cmd = env.rhand_bare();
    cmd.args(args);
    for key in CALLER_KEYS {
        cmd.env_remove(key);
    }
    if let Some((key, id)) = caller {
        cmd.env(key, id);
    }
    cmd.output().unwrap()
}

fn ok(out: Output) -> String {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn rows(env: &TestEnv, args: &[&str], caller: Option<(&str, &str)>) -> Vec<Value> {
    ok(command(env, args, caller))
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn launch(env: &TestEnv, session: &str, cwd: &str, script: &str) -> Value {
    let out = command(
        env,
        &[
            "run", "-H", "shell", "--json", "--cwd", cwd, "--tag", "team=r26", script,
        ],
        Some(("CODEX_THREAD_ID", session)),
    );
    // A nonzero shell exit deliberately supplies a real failed run.
    assert!(matches!(out.status.code(), Some(0 | 1)), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn brief_settled_and_failed_runs_and_default_json() {
    let env = env();
    let run = launch(&env, "one", ".", "printf ok");
    let id = run["run_id"].as_str().unwrap();
    let state = &rows(&env, &["status", id], None)[0];
    assert_eq!(state, &rows(&env, &["status", id, "--json"], None)[0]);
    let brief = ok(command(&env, &["status", id, "--brief"], None));
    let fields: Vec<_> = brief.trim_end().split(' ').collect();
    assert_eq!(fields.len(), 7, "{brief}");
    assert_eq!(&fields[..4], &[id, "settled/succeeded", "shell/-", "e=-"]);
    assert!(fields[4].starts_with("started="));
    assert!(fields[4].ends_with('Z'));
    assert_eq!(fields[4].len(), "started=00:00:00Z".len());
    assert!(fields[5].starts_with("last_event="));
    // Tags and any optional failure are appended after the fixed fields.
    assert!(brief.contains("tags=team=r26"));
    assert!(!brief.trim_end_matches('\n').chars().any(char::is_control));
    let failed = launch(&env, "two", ".", "exit 7");
    let failed_id = failed["run_id"].as_str().unwrap();
    let brief = ok(command(&env, &["status", failed_id, "--brief"], None));
    let class = failed["failure"]["class"].as_str().unwrap();
    assert!(brief.contains("settled/failed shell/-"), "{brief}");
    assert!(brief.ends_with(&format!("failure={class}\n")), "{brief}");
    let listed = ok(command(&env, &["runs", "--brief"], None));
    assert_eq!(listed.lines().count(), 2);
    assert!(listed.contains(&brief));
    assert_eq!(
        rows(&env, &["runs"], None),
        rows(&env, &["runs", "--json"], None)
    );
}

#[test]
fn brief_live_run_and_untrusted_tags_are_single_line() {
    let env = env();
    let out = ok(command(
        &env,
        &[
            "run",
            "-H",
            "shell",
            "--detach",
            "--json",
            "--tag",
            "note=a\nb\u{1b}[2J",
            "echo $$ > started; while [ ! -f release ]; do sleep 0.02; done; printf done",
        ],
        None,
    ));
    let handle: Value = serde_json::from_str(&out).unwrap();
    let id = handle["run_id"].as_str().unwrap();
    struct CancelOnDrop<'a>(&'a TestEnv, &'a str);
    impl Drop for CancelOnDrop<'_> {
        fn drop(&mut self) {
            let _ = command(self.0, &["cancel", self.1, "--wait", "10"], None);
        }
    }
    let _cleanup = CancelOnDrop(&env, id);
    common::Marker::wait(&env.work, "started", std::time::Duration::from_secs(10));
    let brief = ok(command(&env, &["status", id, "--brief"], None));
    assert!(
        brief.starts_with(&format!("{id} running shell/- e=- started=")),
        "{brief}"
    );
    assert_eq!(brief.lines().count(), 1);
    assert!(!brief.trim_end_matches('\n').chars().any(char::is_control));
    assert!(brief.contains("tags=note=a_b_[2J"), "{brief}");
    assert!(!brief.contains("failure="));
    assert!(brief.contains(" last_event=- "), "{brief}");
    std::fs::write(env.work.join("release"), "go").unwrap();
    ok(command(&env, &["wait", id, "--timeout", "10"], None));
}

#[test]
fn projection_preserves_order_and_rejects_unknown_fields_even_without_runs() {
    let env = env();
    let bad = command(&env, &["runs", "--fields", "invented"], None);
    assert_eq!(bad.status.code(), Some(2));
    let error = String::from_utf8_lossy(&bad.stderr);
    assert!(
        error.contains("invented") && error.contains("valid") && error.contains("run_id"),
        "{error}"
    );
    let run = launch(&env, "one", ".", "printf ok");
    let id = run["run_id"].as_str().unwrap();
    let projected = ok(command(
        &env,
        &["status", id, "--fields", "state,run_id,run_dir,caller"],
        None,
    ));
    assert!(
        projected.starts_with(&format!(
            "{{\"state\":\"settled\",\"run_id\":\"{id}\",\"run_dir\":"
        )),
        "{projected}"
    );
    let row: Value = serde_json::from_str(&projected).unwrap();
    assert_eq!(row.as_object().unwrap().len(), 4);
    assert!(std::path::Path::new(row["run_dir"].as_str().unwrap()).is_absolute());
    assert_eq!(row["caller"]["session_id"], "one");
    let projected = ok(command(
        &env,
        &[
            "runs",
            "--fields",
            "state,run_id,context,on_settle",
            "--json",
        ],
        None,
    ));
    assert_eq!(
        projected,
        format!(
            "{{\"state\":\"settled\",\"run_id\":\"{id}\",\"context\":null,\"on_settle\":null}}\n"
        )
    );
    for args in [
        vec!["status", id, "--fields", "invented"],
        vec!["runs", "--fields", "run_dir"],
    ] {
        let out = command(&env, &args, None);
        assert_eq!(out.status.code(), Some(2));
    }
    let hooked: Value = serde_json::from_str(&ok(command(
        &env,
        &[
            "run",
            "-H",
            "shell",
            "--json",
            "--on-settle",
            "true",
            "printf ok",
        ],
        None,
    )))
    .unwrap();
    let hooked_id = hooked["run_id"].as_str().unwrap();
    let projected = rows(
        &env,
        &["status", hooked_id, "--fields", "run_id,on_settle"],
        None,
    );
    assert_eq!(projected[0]["run_id"], hooked_id);
    assert!(projected[0]["on_settle"].is_string(), "{projected:?}");
    let listed = rows(&env, &["runs", "--fields", "run_id,on_settle"], None);
    assert!(listed
        .iter()
        .any(|row| row["run_id"] == hooked_id && row["on_settle"].is_string()));
}

#[test]
fn caller_filters_are_exact_use_ledger_detection_and_precede_limit() {
    let env = env();
    let own = launch(&env, "own", ".", "printf ok");
    launch(&env, "own-other", ".", "printf ok");
    launch(&env, "another", ".", "printf ok");
    let args = [
        "runs",
        "--caller-session",
        "own",
        "--limit",
        "1",
        "--tag",
        "team=r26",
        "--harness",
        "shell",
        "--status",
        "succeeded",
        "--since",
        "24h",
    ];
    let expected = rows(&env, &args, None);
    assert_eq!(expected.len(), 1);
    assert_eq!(expected[0]["run_id"], own["run_id"]);
    for key in CALLER_KEYS {
        assert_eq!(
            rows(
                &env,
                &["runs", "--mine", "--limit", "1"],
                Some((key, "own"))
            ),
            expected
        );
    }
    assert!(rows(&env, &["runs", "--caller-session", "ow"], None).is_empty());
    let out = command(&env, &["runs", "--mine"], None);
    assert_eq!(out.status.code(), Some(2));
    let error = String::from_utf8_lossy(&out.stderr);
    for key in CALLER_KEYS {
        assert!(error.contains(key), "{error}");
    }
    assert!(error.contains("--caller-session"), "{error}");
}

#[test]
fn cwd_prefix_resolves_paths_matches_components_and_combines_with_caller() {
    let env = env();
    for dir in ["a", "a/child", "ab"] {
        std::fs::create_dir_all(env.work.join(dir)).unwrap();
    }
    let parent = launch(&env, "own", "a", "printf ok");
    let nested = launch(&env, "own", "a/child", "printf ok");
    launch(&env, "own", "ab", "printf ok");
    launch(&env, "other", "a", "printf ok");
    let args = [
        "runs",
        "--cwd-prefix",
        "a",
        "--caller-session",
        "own",
        "--limit",
        "0",
    ];
    let found = rows(&env, &args, None);
    assert_eq!(
        found.iter().map(|row| &row["run_id"]).collect::<Vec<_>>(),
        vec![&nested["run_id"], &parent["run_id"]]
    );
    let limited = rows(
        &env,
        &[
            "runs",
            "--cwd-prefix",
            "./a/../a",
            "--caller-session",
            "own",
            "--limit",
            "1",
        ],
        None,
    );
    assert_eq!(limited.len(), 1);
    assert_eq!(limited[0]["run_id"], nested["run_id"]);
    std::os::unix::fs::symlink(env.work.join("a"), env.work.join("alias")).unwrap();
    assert_eq!(
        found,
        rows(
            &env,
            &[
                "runs",
                "--cwd-prefix",
                "alias",
                "--caller-session",
                "own",
                "--limit",
                "0"
            ],
            None
        )
    );
}

#[test]
fn conflicts_and_help_make_compact_discovery_findable() {
    let env = env();
    for args in [
        vec!["status", "id", "--brief", "--json"],
        vec!["status", "id", "--brief", "--fields", "run_id"],
        vec!["runs", "--brief", "--json"],
        vec!["runs", "--brief", "--fields", "run_id"],
        vec!["runs", "--mine", "--caller-session", "id"],
        vec!["runs", "--cwd", ".", "--cwd-prefix", "."],
    ] {
        let out = command(&env, &args, None);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("cannot be used with"));
    }
    let help = ok(command(&env, &["--help"], None));
    let status = help
        .lines()
        .find(|line| line.trim_start().starts_with("status "))
        .unwrap();
    let runs = help
        .lines()
        .find(|line| line.trim_start().starts_with("runs "))
        .unwrap();
    assert!(status.contains("--brief"), "{help}");
    assert!(
        runs.contains("--brief") && runs.contains("--mine"),
        "{help}"
    );
}
