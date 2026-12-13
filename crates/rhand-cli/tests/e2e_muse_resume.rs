//! Real Muse echo regressions plus a gated minimal Meta smoke.
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct MuseEnv {
    root: tempfile::TempDir,
    binary: Option<PathBuf>,
}

impl MuseEnv {
    fn new() -> Self {
        Self {
            root: tempfile::tempdir().unwrap(),
            binary: None,
        }
    }

    fn rhand(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rhand"));
        command
            .env("RHAND_HOME", self.root.path().join("rhand"))
            .env("RHAND_NO_USER_CONFIG", "1")
            .env("XDG_DATA_HOME", self.root.path().join("data"))
            .env("XDG_CONFIG_HOME", self.root.path().join("config"))
            .env("XDG_STATE_HOME", self.root.path().join("state"))
            .env("MUSE_AUTH_PATH", self.root.path().join("absent-auth.json"))
            .env("MUSE_NO_AUTO_UPDATE", "1")
            .env_remove("RHAND_HOST")
            .env_remove("RHAND_BILLING_GUARD")
            .current_dir(self.root.path());
        if let Some(binary) = &self.binary {
            command.env("RHAND_MUSE_BIN", binary);
        }
        command
    }

    fn run(&self, prompt: &str, resume: Option<&str>) -> (Output, Value) {
        let mut command = self.rhand();
        command
            .args(["run", "-H", "muse", "--json", "--timeout", "30", "--cwd"])
            .arg(self.root.path());
        if let Some(id) = resume {
            command.args(["--resume", id]);
        }
        self.echo(command, prompt)
    }

    fn echo(&self, mut command: Command, prompt: &str) -> (Output, Value) {
        // Echo/session tests exercise persistence, not sandbox health (covered separately).
        command.arg("--disable-sandbox");
        let output = command
            .arg(prompt)
            .args([
                "--",
                "--provider",
                "echo",
                "--disable-reminders",
                "--no-foreign-personal-context",
                "--max-model-steps",
                "1",
            ])
            .output()
            .expect("install Muse Code or set RHAND_MUSE_BIN to its executable");
        let result = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "expected rhand JSON: {error}; exit={:?}; stderr={}",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr)
            )
        });
        (output, result)
    }

    fn session(&self, id: &str) -> Option<PathBuf> {
        fn find(directory: &Path, id: &str) -> Option<PathBuf> {
            if !directory.exists() {
                return None;
            }
            for entry in std::fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                if path.file_name().and_then(|name| name.to_str()) == Some(id) {
                    let log = path.join("session.jsonl");
                    if log.is_file() {
                        return Some(log);
                    }
                }
                if path.is_dir() {
                    if let Some(log) = find(&path, id) {
                        return Some(log);
                    }
                }
            }
            None
        }
        find(&self.root.path().join("data/muse/sessions"), id)
    }
}

#[test]
fn free_muse_missing_resume_is_typed_failure_without_creating_session() {
    let mut env = MuseEnv::new();
    // A real executable tripwire: preflight must refuse without invoking any native CLI.
    env.binary = Some("/bin/false".into());
    let missing = "11111111-2222-4333-8444-555555555555";
    assert!(env.session(missing).is_none());
    let (output, result) = env.run("RHAND_MUSE_MISSING", Some(missing));
    assert_eq!(result["status"], "failed", "{result}");
    assert!(!output.status.success(), "{result}");
    let run_dir = Path::new(result["run_dir"].as_str().unwrap());
    let persisted: Value =
        serde_json::from_slice(&std::fs::read(run_dir.join("result.json")).unwrap()).unwrap();
    assert_eq!(persisted, result);
    assert!(
        result["exit"]["code"].is_null(),
        "a child was spawned: {result}"
    );
    assert!(
        !env.root.path().join("data/muse").exists(),
        "Muse was spawned"
    );
    assert_eq!(result["failure"]["class"], "invalid_request", "{result}");
    assert_eq!(
        result["failure"]["native_code"], "session_not_found",
        "{result}"
    );
    assert!(result["native_session_id"].is_null(), "{result}");
    assert!(result["failure"]["message"]
        .as_str()
        .unwrap()
        .contains("--resume"));
    assert!(
        env.session(missing).is_none(),
        "missing resume created a fresh session"
    );
}

#[test]
#[ignore = "live: RHAND_LIVE=1, installed CLI, no model call"]
fn free_muse_header_credential_is_scrubbed_from_native_and_public_records() {
    assert_eq!(std::env::var("RHAND_LIVE").as_deref(), Ok("1"));
    const SECRET: &str = "REVIEW_FAKE_SECRET_123456";
    let env = MuseEnv::new();
    let git = Command::new("git")
        .args(["init", "-q"])
        .arg(env.root.path())
        .output()
        .unwrap();
    assert!(
        git.status.success(),
        "{}",
        String::from_utf8_lossy(&git.stderr)
    );
    let mut command = env.rhand();
    command
        .args(["run", "-H", "muse", "--json", "--timeout", "30"])
        .env(
            "MUSE_CUSTOM_HEADERS",
            format!("X-Access-Token: {SECRET}\nX-Audit: audit-marker"),
        );
    let (output, result) = env.echo(command, &format!("X-Access-Token: {SECRET}"));
    assert!(output.status.success(), "{result}");
    assert_eq!(result["status"], "succeeded");
    assert!(!result.to_string().contains(SECRET));
    let dir = Path::new(result["run_dir"].as_str().unwrap());
    for name in [
        "request.json",
        "events.ndjson",
        "result.json",
        "stdout.native",
        "stderr.log",
        "muse-prompt.txt",
    ] {
        let text = std::fs::read_to_string(dir.join(name)).unwrap();
        assert!(!text.contains(SECRET), "{name} leaked the credential");
    }
    assert!(result["route"]["conflicts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|name| name == "MUSE_CUSTOM_HEADERS"));
    assert!(result["final_text"]
        .as_str()
        .unwrap()
        .contains("X-Access-Token"));
}

#[test]
#[ignore = "live: RHAND_LIVE=1; Muse missing native credentials, no model call"]
fn free_muse_launcher_auth_override_is_not_native_login_evidence() {
    assert_eq!(std::env::var("RHAND_LIVE").as_deref(), Ok("1"));
    let env = MuseEnv::new();
    let decoy = env.root.path().join("launcher-auth.json");
    std::fs::write(
        &decoy,
        r#"{"providers":{"meta":{"mechanism":"oauth","obtained_via":"RHAND_DECOY","subs_active":true}}}"#,
    )
    .unwrap();
    let output = env
        .rhand()
        .env("MUSE_AUTH_PATH", decoy)
        .env_remove("META_API_KEY")
        .args([
            "run",
            "-H",
            "muse",
            "--json",
            "--timeout",
            "10",
            "--disable-sandbox",
            "hi",
            "--",
            "--provider",
            "meta",
        ])
        .output()
        .expect("installed Muse CLI");
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["status"], "failed", "{result}");
    assert_eq!(result["failure"]["class"], "auth", "{result}");
    assert!(result["route"]["evidence"].is_null(), "{result}");
    assert!(!result.to_string().contains("RHAND_DECOY"));
}

#[test]
#[ignore = "live paid: RHAND_LIVE=1; Muse spark minimal, one model call"]
fn paid_muse_meta_smoke() {
    // MCP opt-in keeps this smoke test exercising the real Muse session path.
    assert_eq!(std::env::var("RHAND_LIVE").as_deref(), Ok("1"));
    let env = MuseEnv::new();
    let auth = rhand_muse::muse_auth_path(None).expect("Muse login path; run muse login first");
    let output = env
        .rhand()
        .env("XDG_CONFIG_HOME", auth.parent().unwrap().parent().unwrap())
        .args([
            "run",
            "-H",
            "muse",
            "-m",
            "muse-spark-1.3",
            "-e",
            "minimal",
            "--perms",
            "read-only",
            "--allow-mcp",
            // Text/usage smoke explicitly opts out; default sandbox admission has its own row.
            "--disable-sandbox",
            "--json",
            "--timeout",
            "45",
            "Reply with exactly OK.",
            "--",
            "--disable-reminders",
            "--no-foreign-personal-context",
            "--max-model-steps",
            "1",
        ])
        .output()
        .expect("installed Muse CLI");
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(output.status.success(), "{result}");
    assert_eq!(result["status"], "succeeded", "{result}");
    assert_eq!(result["final_text"], "OK", "{result}");
    assert_eq!(result["model"]["requested"], "muse-spark-1.3");
    assert_eq!(result["model"]["served"], "muse-spark-1.3", "{result}");
    assert!(result["usage"]["input_tokens"].as_u64().is_some());
    assert!(result["usage"]["output_tokens"].as_u64().is_some());
    assert!(result["evidence"]
        .as_str()
        .is_some_and(|evidence| evidence.starts_with("turn_completed@")));
}

#[test]
#[ignore = "live paid: RHAND_LIVE=1; Muse spark minimal on the muse-subscription route, one model call"]
fn paid_muse_subscription_route_smoke() {
    assert_eq!(std::env::var("RHAND_LIVE").as_deref(), Ok("1"));
    let env = MuseEnv::new();
    let auth = rhand_muse::muse_auth_path(None).expect("Muse login path; run muse login first");
    let output = env
        .rhand()
        .env("XDG_CONFIG_HOME", auth.parent().unwrap().parent().unwrap())
        // MuseEnv pins `MUSE_AUTH_PATH` to an absent file; it is
        // billing-sensitive, so it would refuse `--require-billing` before the
        // route is even judged. An ambient `META_API_KEY` is left in place:
        // stripping it is the route's job.
        .env_remove("MUSE_AUTH_PATH")
        .env_remove("MUSE_CUSTOM_HEADERS")
        .args([
            "run",
            "-H",
            "muse",
            "-m",
            "muse-spark-1.3",
            "-e",
            "minimal",
            "--route",
            "muse-subscription",
            "--require-billing",
            "subscription",
            "--perms",
            "read-only",
            "--allow-mcp",
            "--disable-sandbox",
            "--json",
            "--timeout",
            "45",
            "OK",
            "--",
            "--disable-reminders",
            "--no-foreign-personal-context",
            "--max-model-steps",
            "1",
        ])
        .output()
        .expect("installed Muse CLI");
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(output.status.success(), "{result}");
    assert_eq!(result["status"], "succeeded", "{result}");
    assert_eq!(result["model"]["served"], "muse-spark-1.3", "{result}");
    assert_eq!(result["route"]["name"], "muse-subscription", "{result}");
    assert_eq!(
        result["route"]["effective_billing"], "subscription",
        "{result}"
    );
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real Muse echo parent attribution, no model spend"]
fn free_muse_parent_session_env_is_not_inherited() {
    assert_eq!(std::env::var("RHAND_LIVE").as_deref(), Ok("1"));
    let env = MuseEnv::new();
    let mut command = env.rhand();
    command
        .args(["run", "-H", "muse", "--json", "--timeout", "30"])
        .env(
            "MUSE_PARENT_SESSION_ID",
            "11111111-2222-4333-8444-555555555555",
        )
        .env(
            "MUSE_PARENT_SESSION_PROJECT",
            "RHAND_FOREIGN_PARENT_PROJECT",
        )
        .env("MUSE_PARENT_SESSION_THREAD", "RHAND_FOREIGN_PARENT_THREAD");
    let (output, result) = env.echo(command, "RHAND_OWN_SESSION");
    assert!(output.status.success(), "{result}");
    assert_eq!(result["status"], "succeeded", "{result}");
    let id = result["native_session_id"].as_str().unwrap();
    let log = std::fs::read_to_string(env.session(id).expect("retained Muse session")).unwrap();
    let records: Vec<Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).expect("retained JSONL"))
        .collect();
    let metadata = records
        .iter()
        .find(|record| record["payload_type"] == "session.opened.observed")
        .expect("native session open metadata");
    assert!(metadata["payload"]["record"].is_object());
    assert!(
        metadata["payload"]["record"]["spawned_by"].is_null(),
        "ambient parent attribution leaked into the native session: {metadata}"
    );
}

#[test]
#[ignore = "live: RHAND_LIVE=1; installed Muse echo, no login or model spend"]
fn free_muse_existing_resume_retains_both_prompts() {
    assert_eq!(
        std::env::var("RHAND_LIVE").as_deref(),
        Ok("1"),
        "set RHAND_LIVE=1 for installed Muse echo"
    );
    let env = MuseEnv::new();
    let (first_output, first) = env.run("RHAND_MUSE_FIRST", None);
    assert!(first_output.status.success(), "{first}");
    assert_eq!(first["status"], "succeeded", "{first}");
    let id = first["native_session_id"].as_str().unwrap();
    let log = env.session(id).expect("Muse must retain the first session");
    let before = std::fs::read_to_string(&log).unwrap();
    assert!(before.contains("RHAND_MUSE_FIRST"));
    assert!(!before.contains("RHAND_MUSE_EXISTING"));

    let (resumed_output, resumed) = env.run("RHAND_MUSE_EXISTING", Some(id));
    assert!(resumed_output.status.success(), "{resumed}");
    assert_eq!(resumed["status"], "succeeded", "{resumed}");
    assert_eq!(resumed["native_session_id"], id, "{resumed}");
    let after = std::fs::read_to_string(log).unwrap();
    assert!(after.contains("RHAND_MUSE_FIRST"));
    assert!(after.contains("RHAND_MUSE_EXISTING"));
    assert!(after.len() > before.len());
}

#[test]
fn free_muse_detached_missing_resume_settles_without_native_child() {
    let mut env = MuseEnv::new();
    env.binary = Some("/bin/false".into());
    let mut command = env.rhand();
    command.args([
        "run",
        "-H",
        "muse",
        "--json",
        "--detach",
        "--resume",
        "11111111-2222-4333-8444-555555555555",
    ]);
    let (launched, acknowledgment) = env.echo(command, "RHAND_MUSE_DETACHED_MISSING");
    assert!(launched.status.success(), "{acknowledgment}");
    assert_eq!(
        String::from_utf8_lossy(&launched.stderr)
            .matches("Preview refused. Check the settled result.")
            .count(),
        1
    );
    let id = acknowledgment["run_id"].as_str().unwrap();
    let waited = env
        .rhand()
        .args(["wait", id, "--timeout", "10"])
        .output()
        .unwrap();
    assert!(!waited.status.success());
    let result: Value = serde_json::from_slice(&waited.stdout).unwrap();
    assert_eq!(result["status"], "failed", "{result}");
    assert_eq!(result["failure"]["class"], "invalid_request", "{result}");
    assert_eq!(
        result["failure"]["native_code"], "session_not_found",
        "{result}"
    );
    assert!(
        result["failure"]["message"]
            .as_str()
            .unwrap()
            .contains("No native process"),
        "{result}"
    );
    assert!(result["native_session_id"].is_null());
    assert!(result["exit"]["code"].is_null());
    let run_dir = Path::new(result["run_dir"].as_str().unwrap());
    for name in ["request.json", "state.json", "result.json"] {
        assert!(run_dir.join(name).is_file(), "missing {name}");
    }
    let state: Value =
        serde_json::from_slice(&std::fs::read(run_dir.join("state.json")).unwrap()).unwrap();
    assert_eq!(state["state"], "settled", "{state}");
    assert_eq!(state["status"], "failed", "{state}");
    assert!(state["child_pid"].is_null(), "{state}");
    assert!(!run_dir.join("muse-prompt.txt").exists());
    assert!(!env.root.path().join("data/muse").exists());
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real Muse echo relative-store and unknown-layout regressions"]
fn free_muse_relative_store_uses_child_cwd_and_unknown_layout_is_unverifiable() {
    assert_eq!(std::env::var("RHAND_LIVE").as_deref(), Ok("1"));
    let env = MuseEnv::new();
    let (seed_output, seed) = env.run("REVIEW_SEED", None);
    assert!(seed_output.status.success(), "{seed}");
    let id = seed["native_session_id"].as_str().unwrap();
    let original_log = env.session(id).unwrap();
    let original = std::fs::read(&original_log).unwrap();
    let child = env.root.path().join("child");
    std::fs::create_dir(&child).unwrap();
    let mut command = env.rhand();
    command
        .env("XDG_DATA_HOME", "data")
        .args(["run", "-H", "muse", "--json", "--timeout", "10", "--cwd"])
        .arg(&child)
        .args(["--resume", id]);
    let (output, result) = env.echo(command, "REVIEW_RELATIVE_XDG");
    assert_eq!(result["status"], "failed", "{result}");
    assert!(!output.status.success());
    assert_eq!(
        result["failure"]["native_code"], "session_not_found",
        "{result}"
    );
    assert!(
        result["failure"]["message"]
            .as_str()
            .unwrap()
            .contains(child.join("data/muse/sessions").to_str().unwrap()),
        "{result}"
    );
    assert!(!child.join("data").exists());
    assert_eq!(std::fs::read(&original_log).unwrap(), original);

    let unknown_data = env.root.path().join("unknown-data");
    let unknown_dir = unknown_data.join("muse/sessions").join(id);
    std::fs::create_dir_all(&unknown_dir).unwrap();
    std::fs::copy(&original_log, unknown_dir.join("session.jsonl")).unwrap();
    let mut command = env.rhand();
    command
        .env("XDG_DATA_HOME", &unknown_data)
        .args(["run", "-H", "muse", "--json", "--resume", id]);
    let (output, result) = env.echo(command, "REVIEW_UNKNOWN_LAYOUT");
    assert!(!output.status.success());
    assert_eq!(result["failure"]["class"], "invalid_request", "{result}");
    assert_eq!(
        result["failure"]["native_code"], "session_unverifiable",
        "{result}"
    );
    let message = result["failure"]["message"].as_str().unwrap();
    assert!(message.contains("1.4.14"), "{message}");
    assert!(
        message.contains(unknown_data.join("muse/sessions").to_str().unwrap()),
        "{message}"
    );
    assert!(result["exit"]["code"].is_null());
    assert_eq!(
        std::fs::read(unknown_dir.join("session.jsonl")).unwrap(),
        original
    );
}
