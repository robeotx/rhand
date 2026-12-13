//! CLI consistency checks against real processes and files; no model spend.
mod common;

use common::{parse_json, require_live, TestEnv};

#[test]
#[ignore = "live: RHAND_LIVE=1; real shell and CLI, no model spend"]
fn free_json_only_run_verbs_accept_json() {
    require_live("free_json_only_run_verbs_accept_json");
    let mut env = TestEnv::new();
    env.with_config(
        "[harnesses.shell]\nbin='/bin/sh'\nargs=['-c', '{prompt}']\nprompt='arg'\noutput='text'\nsuccess='exit_code'\n",
    );
    let run = env
        .rhand_bare()
        .args(["run", "-H", "shell", "--json", "printf ok"])
        .output()
        .unwrap();
    assert!(run.status.success(), "{run:?}");
    let value = parse_json(&run.stdout);
    let id = value["run_id"].as_str().unwrap();
    let mut rejected = Vec::new();
    for args in [
        vec!["result", id],
        vec!["status", id],
        vec!["cancel", id],
        vec!["runs"],
        vec!["logs", id],
    ] {
        let plain = env.rhand_bare().args(&args).output().unwrap();
        assert!(plain.status.success(), "{args:?}: {plain:?}");
        let flagged = env.rhand_bare().args(&args).arg("--json").output().unwrap();
        if !flagged.status.success() {
            rejected.push(format!(
                "{args:?}: {}",
                String::from_utf8_lossy(&flagged.stderr)
            ));
            continue;
        }
        assert_eq!(plain.stdout, flagged.stdout, "{args:?}");
    }
    assert!(rejected.is_empty(), "{}", rejected.join("\n"));
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real CLI and empty session store, no model spend"]
fn free_other_json_only_verbs_accept_json() {
    require_live("free_other_json_only_verbs_accept_json");
    let env = TestEnv::new();
    let codex_home = env.path("codex-home");
    std::fs::create_dir(&codex_home).unwrap();
    let mut rejected = Vec::new();
    for args in [
        vec!["schema", "run-result"],
        vec!["sessions", "list", "-H", "codex"],
        vec!["describe", "-H", "codex", "-m", "gpt-mini"],
    ] {
        let plain = env
            .rhand_bare()
            .env("CODEX_HOME", &codex_home)
            .args(&args)
            .output()
            .unwrap();
        assert!(plain.status.success(), "{args:?}: {plain:?}");
        let flagged = env
            .rhand_bare()
            .env("CODEX_HOME", &codex_home)
            .args(&args)
            .arg("--json")
            .output()
            .unwrap();
        if !flagged.status.success() {
            rejected.push(format!(
                "{args:?}: {}",
                String::from_utf8_lossy(&flagged.stderr)
            ));
            continue;
        }
        assert_eq!(plain.stdout, flagged.stdout, "{args:?}");
    }
    assert!(rejected.is_empty(), "{}", rejected.join("\n"));
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real CLI, no model spend"]
fn free_top_level_help_explains_wait_stalled_exit() {
    require_live("free_top_level_help_explains_wait_stalled_exit");
    let out = TestEnv::new().rhand_bare().arg("--help").output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    let exits = text
        .lines()
        .find(|line| line.starts_with("Exit codes:"))
        .unwrap();
    assert!(exits.contains("75") && exits.contains("stalled"), "{exits}");
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real CLI, no model spend"]
fn free_run_perms_help_matches_native_argv() {
    require_live("free_run_perms_help_matches_native_argv");
    let env = TestEnv::new();
    let out = env.rhand_bare().args(["run", "--help"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let help = String::from_utf8(out.stdout)
        .unwrap()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for meaning in [
        "native: pass no permission flags",
        "read-only shell",
        "shell needing approval is denied in -p",
        "workspace writes",
        "unsandboxed shell",
        "rhand describe",
    ] {
        assert!(help.contains(meaning), "missing {meaning}: {help}");
    }
    for (harness, level, flags) in [
        ("claude", "read-only", vec!["--permission-mode", "plan"]),
        (
            "claude",
            "workspace-write",
            vec!["--permission-mode", "acceptEdits"],
        ),
        ("claude", "yolo", vec!["--dangerously-skip-permissions"]),
        ("codex", "read-only", vec!["--sandbox", "read-only"]),
        (
            "codex",
            "workspace-write",
            vec!["--sandbox", "workspace-write"],
        ),
        (
            "codex",
            "yolo",
            vec!["--dangerously-bypass-approvals-and-sandbox"],
        ),
    ] {
        assert!(help.contains(&flags.join(" ")), "missing {flags:?}: {help}");
        let mut cmd = env.rhand_bare();
        cmd.args(["describe", "-H", harness, "--perms", level]);
        // This preview checks shell/file argv only; no native process is launched.
        if harness == "codex" && level == "read-only" {
            cmd.arg("--allow-mcp");
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let described = parse_json(&out.stdout);
        let argv: Vec<_> = described["command"]["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(
            argv.windows(flags.len()).any(|args| args == flags),
            "{harness}/{level}: {argv:?}"
        );
    }
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real CLI, no model spend"]
fn free_wait_help_explains_outcomes_and_prior_silence() {
    require_live("free_wait_help_explains_outcomes_and_prior_silence");
    let out = TestEnv::new()
        .rhand_bare()
        .args(["wait", "--help"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let help = String::from_utf8(out.stdout)
        .unwrap()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for teaching in [
        "Exit 75",
        "JSON outcome",
        "stalled",
        "still_running",
        "existing silence counts",
        "last native-output mtime",
        "request creation",
    ] {
        assert!(help.contains(teaching), "missing {teaching}: {help}");
    }
    assert!(!help.contains("unchanged"), "{help}");
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real shell and run stores, no model spend"]
fn free_help_reports_home_default() {
    require_live("free_help_reports_home_default");
    let mut env = TestEnv::new();
    env.with_config("[harnesses.shell]\nbin='/bin/sh'\nargs=['-c', '{prompt}']\nprompt='arg'\noutput='text'\nsuccess='exit_code'\n");
    let out = env.rhand_bare().arg("--help").output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let help = String::from_utf8(out.stdout).unwrap();
    for path in [
        "$XDG_STATE_HOME/rhand",
        "~/.local/state/rhand",
        "RHAND_HOME/runs",
    ] {
        assert!(help.contains(path), "missing {path}: {help}");
    }
    let user_home = env.path("user-home");
    let state_home = env.path("state-home");
    for xdg in [false, true] {
        let mut cmd = env.rhand_bare();
        cmd.env_remove("RHAND_HOME")
            .env_remove("XDG_STATE_HOME")
            .env("HOME", &user_home);
        if xdg {
            cmd.env("XDG_STATE_HOME", &state_home);
        }
        let out = cmd
            .args(["run", "-H", "shell", "--json", "printf ok"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let value = parse_json(&out.stdout);
        let run_dir = std::path::Path::new(value["run_dir"].as_str().unwrap());
        let parent = if xdg {
            state_home.join("rhand/runs")
        } else {
            user_home.join(".local/state/rhand/runs")
        };
        assert_eq!(run_dir.parent().unwrap(), parent);
    }
}
