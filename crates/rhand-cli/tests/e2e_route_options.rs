//! Real-binary E2E tests for fail-closed route options (`env_files`, `models`, `expires_at`)
//! and Muse billing evidence check (no model calls, no mocks).
mod common;

use common::TestEnv;
use serde_json::{json, Value};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Format a UTC `SystemTime` as an RFC 3339 timestamp with `Z` offset.
fn rfc3339_utc(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

#[cfg(unix)]
fn write_mode(path: &Path, content: &str, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn assert_dir_excludes(dir: &Path, secret: &str) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            assert_dir_excludes(&path, secret);
        } else {
            let bytes = std::fs::read(&path).unwrap();
            let text = String::from_utf8_lossy(&bytes);
            assert!(
                !text.contains(secret),
                "secret leaked into {}",
                path.display()
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn route_env_files_models_expiry_describe_list_run_status_and_redaction() {
    let env = TestEnv::new();
    let user_home = env.dir.path().join("user-home");
    let secret = "rhand-e2e-fake-secret-9876543210";
    let bad_secret = "rhand-e2e-badmode-secret-11111111";

    let ok_key = user_home.join(".secrets/route_key");
    let bad_key = user_home.join(".secrets/bad_key");
    write_mode(&ok_key, &format!("{secret}\n"), 0o600);
    write_mode(&bad_key, &format!("{bad_secret}\n"), 0o644);
    // The child must receive the key file's value: the harness compares its env against the
    // file by path, so the secret itself never appears in argv or the run dir.
    let ok_key_s = ok_key.display().to_string();

    let future_expiry = rfc3339_utc(SystemTime::now() + Duration::from_secs(180));
    let config_toml = format!(
        r#"
[harnesses.echo-sh]
bin = "/bin/sh"
args = ["-c", "test \"$MY_API_KEY\" = \"$(cat '{ok_key_s}')\" && printf ok"]
model_args = ["--", "{{model}}"]
prompt = "stdin"
output = "text"
success = "exit_code"

[routes.active]
description = "Temporary key-file route"
harness = "echo-sh"
billing = "payg"
model = "allowed-a"
models = ["allowed-a", "allowed-b"]
expires_at = "{future_expiry}"
[routes.active.env_files]
MY_API_KEY = "~/.secrets/route_key"

[routes.expired]
harness = "echo-sh"
billing = "payg"
expires_at = "2020-01-01T00:00:00Z"
[routes.expired.env_files]
MY_API_KEY = "~/.secrets/route_key"

[routes.badmode]
harness = "echo-sh"
billing = "payg"
[routes.badmode.env_files]
MY_API_KEY = "~/.secrets/bad_key"
"#
    );
    let user_cfg = user_home.join(".config/rhand/config.toml");
    std::fs::create_dir_all(user_cfg.parent().unwrap()).unwrap();
    std::fs::write(&user_cfg, config_toml).unwrap();

    let rhand = || {
        let mut cmd = env.rhand_bare();
        cmd.env_remove("RHAND_NO_USER_CONFIG")
            .env_remove("RHAND_CONFIG")
            .env("HOME", &user_home);
        cmd
    };

    // 1. `rhand list routes` (text and JSON) shows env_files paths, models, expires_at, never values.
    let list_text = rhand().args(["list", "routes"]).output().unwrap();
    assert!(
        list_text.status.success(),
        "{}",
        String::from_utf8_lossy(&list_text.stderr)
    );
    let list_stdout = String::from_utf8_lossy(&list_text.stdout);
    let list_stderr = String::from_utf8_lossy(&list_text.stderr);
    assert!(
        list_stdout.contains("MY_API_KEY=~/.secrets/route_key")
            && list_stdout.contains("models=[allowed-a,allowed-b]")
            && list_stdout.contains(&format!("expires_at={future_expiry}")),
        "{list_stdout}"
    );
    assert!(!list_stdout.contains(secret) && !list_stderr.contains(secret));

    let list_json = rhand().args(["list", "routes", "--json"]).output().unwrap();
    assert!(list_json.status.success());
    let routes_val: Value = serde_json::from_slice(&list_json.stdout).unwrap();
    assert_eq!(
        routes_val["active"]["env_files"]["MY_API_KEY"],
        "~/.secrets/route_key"
    );
    assert_eq!(
        routes_val["active"]["models"],
        json!(["allowed-a", "allowed-b"])
    );
    assert_eq!(routes_val["active"]["expires_at"], future_expiry);
    assert!(!String::from_utf8_lossy(&list_json.stdout).contains(secret));

    // 2. `rhand describe` shows models, expires_at, env_files path, capped timeout + provenance,
    //    and leaks no secret value.
    let desc = rhand()
        .args([
            "describe",
            "-H",
            "echo-sh",
            "--route",
            "active",
            "--timeout",
            "3600",
            "hello",
        ])
        .output()
        .unwrap();
    assert!(
        desc.status.success(),
        "{}",
        String::from_utf8_lossy(&desc.stderr)
    );
    let desc_stdout = String::from_utf8_lossy(&desc.stdout);
    let desc_stderr = String::from_utf8_lossy(&desc.stderr);
    assert!(!desc_stdout.contains(secret) && !desc_stderr.contains(secret));
    let plan: Value = serde_json::from_str(&desc_stdout).unwrap();
    assert_eq!(plan["request"]["model"], "allowed-a");
    assert_eq!(
        plan["request"]["route"]["env_set"]["MY_API_KEY"],
        "<redacted>"
    );
    assert_eq!(
        plan["route"]["env_files"]["MY_API_KEY"],
        "~/.secrets/route_key"
    );
    assert_eq!(plan["route"]["models"], json!(["allowed-a", "allowed-b"]));
    assert_eq!(plan["route"]["expires_at"], future_expiry);
    let capped = plan["request"]["timeout_secs"]
        .as_u64()
        .expect("capped timeout");
    assert!((1..=180).contains(&capped), "capped={capped}");
    assert_eq!(plan["provenance"]["timeout_secs"], "route_expiry");
    assert_eq!(plan["invocation"]["timeout_secs"]["value"], capped);
    assert_eq!(plan["invocation"]["timeout_secs"]["source"], "route_expiry");

    // 3. Real foreground run via `/bin/sh` (no model calls): secret never lands in stdout,
    //    stderr, or any run-dir file; `rhand status` shows the expiry cap provenance.
    let run_out = rhand()
        .args([
            "run",
            "-H",
            "echo-sh",
            "--route",
            "active",
            "--timeout",
            "3600",
            "--json",
            "hello",
        ])
        .output()
        .unwrap();
    assert!(
        run_out.status.success(),
        "{}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    let run_stdout = String::from_utf8_lossy(&run_out.stdout);
    let run_stderr = String::from_utf8_lossy(&run_out.stderr);
    assert!(!run_stdout.contains(secret) && !run_stderr.contains(secret));
    let res: Value = serde_json::from_str(&run_stdout).unwrap();
    assert_eq!(res["status"], "succeeded");
    let run_id = res["run_id"].as_str().unwrap();
    let run_dir = Path::new(res["run_dir"].as_str().unwrap());
    assert_dir_excludes(run_dir, secret);

    let status_out = rhand().args(["status", run_id]).output().unwrap();
    assert!(status_out.status.success());
    let status_val: Value = serde_json::from_slice(&status_out.stdout).unwrap();
    let status_timeout = status_val["invocation"]["timeout_secs"]["value"]
        .as_u64()
        .unwrap();
    assert!((1..=180).contains(&status_timeout));
    assert_eq!(
        status_val["invocation"]["timeout_secs"]["source"],
        "route_expiry"
    );

    // 4. Detached run with --no-timeout gets the same route_expiry cap and leaks no secret.
    let det = rhand()
        .args([
            "run",
            "-H",
            "echo-sh",
            "--route",
            "active",
            "--no-timeout",
            "--detach",
            "--json",
            "hello",
        ])
        .output()
        .unwrap();
    assert!(
        det.status.success(),
        "{}",
        String::from_utf8_lossy(&det.stderr)
    );
    assert!(!String::from_utf8_lossy(&det.stdout).contains(secret));
    assert!(!String::from_utf8_lossy(&det.stderr).contains(secret));
    let det_val: Value = serde_json::from_slice(&det.stdout).unwrap();
    let det_id = det_val["run_id"].as_str().unwrap();
    let det_dir = Path::new(det_val["run_dir"].as_str().unwrap());
    let wait_out = rhand()
        .args(["wait", det_id, "--timeout", "15"])
        .output()
        .unwrap();
    assert!(
        wait_out.status.success(),
        "{}",
        String::from_utf8_lossy(&wait_out.stderr)
    );
    assert_dir_excludes(det_dir, secret);
    let det_status: Value =
        serde_json::from_slice(&rhand().args(["status", det_id]).output().unwrap().stdout).unwrap();
    assert_eq!(
        det_status["status"], "succeeded",
        "detached child must receive MY_API_KEY"
    );
    let det_timeout = det_status["invocation"]["timeout_secs"]["value"]
        .as_u64()
        .unwrap();
    assert!((1..=180).contains(&det_timeout));
    assert_eq!(
        det_status["invocation"]["timeout_secs"]["source"],
        "route_expiry"
    );

    // 5. Expired copy of the route refuses, naming the expiry.
    let exp = rhand()
        .args(["describe", "-H", "echo-sh", "--route", "expired", "hello"])
        .output()
        .unwrap();
    assert_eq!(exp.status.code(), Some(2));
    let exp_err = String::from_utf8_lossy(&exp.stderr);
    assert!(
        exp_err.contains("2020-01-01T00:00:00Z") && exp_err.contains("expired"),
        "{exp_err}"
    );
    assert!(!exp_err.contains(secret));

    // 6. 0644 key file refuses with chmod 600 hint and never leaks contents.
    let bad = rhand()
        .args(["describe", "-H", "echo-sh", "--route", "badmode", "hello"])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));
    let bad_err = String::from_utf8_lossy(&bad.stderr);
    assert!(
        bad_err.contains("MY_API_KEY")
            && bad_err.contains(&format!("chmod 600 {}", bad_key.display()))
            && !bad_err.contains(bad_secret),
        "{bad_err}"
    );

    // 7. Disallowed model refuses, listing allowed ids.
    let disallowed = rhand()
        .args([
            "describe",
            "-H",
            "echo-sh",
            "--route",
            "active",
            "-m",
            "disallowed-x",
            "hello",
        ])
        .output()
        .unwrap();
    assert_eq!(disallowed.status.code(), Some(2));
    let dis_err = String::from_utf8_lossy(&disallowed.stderr);
    assert!(
        dis_err.contains("disallowed-x")
            && dis_err.contains("allowed-a")
            && dis_err.contains("allowed-b"),
        "{dis_err}"
    );
}

#[cfg(unix)]
#[test]
fn muse_env_files_meta_api_key_billing_and_muse_subscription_unset() {
    use rhand_config::{Config, Overrides};
    use rhand_core::{Billing, Harness, Registry};
    use std::sync::Arc;

    let tmp = tempfile::tempdir().unwrap();
    let key_path = tmp.path().join("meta.key");
    let secret = "fake-meta-api-key-00001111";
    write_mode(&key_path, &format!("{secret}\n"), 0o600);

    let auth_file = tmp.path().join("auth.json");
    std::fs::write(
        &auth_file,
        r#"{"providers":{"meta":{"mechanism":"oauth","obtained_via":"browser","subs_active":true}}}"#,
    )
    .unwrap();

    let mut cfg = Config::builtin();
    cfg.merge(
        Config::from_toml_str(&format!(
            r#"
            [routes.muse-key-file]
            harness = "muse"
            billing = "payg"
            model = "muse-ember-1.1"
            models = ["muse-ember-1.1"]
            [routes.muse-key-file.env_files]
            META_API_KEY = "{}"
            "#,
            key_path.display()
        ))
        .unwrap(),
    );

    let mut reg = Registry::new();
    reg.register(Arc::new(rhand_muse::Muse::new()));

    // Route whose env_files sets META_API_KEY types billing evidence as pay-as-you-go.
    let resolved = cfg
        .resolve(
            &Overrides {
                prompt: "hi".into(),
                harness: Some("muse".into()),
                route: Some("muse-key-file".into()),
                ..Default::default()
            },
            &reg,
        )
        .unwrap();
    assert_eq!(resolved.request.model.as_deref(), Some("muse-ember-1.1"));
    assert!(rhand_muse::api_key_in_child_env(&resolved.request));
    let ev = rhand_muse::billing_evidence(&resolved.request, Some(&auth_file))
        .expect("billing evidence");
    assert!(ev.starts_with("META_API_KEY is set"), "{ev}");
    assert!(!ev.contains(secret), "{ev}");
    assert_eq!(
        rhand_muse::Muse::new().billing_from_evidence(&ev, &["META_API_KEY".into()]),
        Some(Billing::Payg)
    );

    // Built-in muse-subscription still unsets META_API_KEY.
    let sub = cfg
        .resolve(
            &Overrides {
                prompt: "hi".into(),
                harness: Some("muse".into()),
                route: Some("muse-subscription".into()),
                ..Default::default()
            },
            &reg,
        )
        .unwrap();
    let sub_route = sub.request.route.as_ref().unwrap();
    assert!(sub_route.env_unset.iter().any(|k| k == "META_API_KEY"));
    assert!(!sub_route.env_set.contains_key("META_API_KEY"));
    assert!(!rhand_muse::api_key_in_child_env(&sub.request));
}

#[cfg(unix)]
#[test]
fn resume_enforces_route_models_expiry_cap_and_env_files() {
    use rhand_core::{Perms, RunRequest};

    let env = TestEnv::new();
    let user_home = env.dir.path().join("resume-home");
    let secret = "rhand-resume-secret-token-7777777";
    let key_path = user_home.join(".secrets/resume_key");
    write_mode(&key_path, &format!("{secret}\n"), 0o600);

    let future_expiry = rfc3339_utc(SystemTime::now() + Duration::from_secs(180));
    let user_cfg = user_home.join(".config/rhand/config.toml");
    std::fs::create_dir_all(user_cfg.parent().unwrap()).unwrap();
    std::fs::write(
        &user_cfg,
        format!(
            r#"
[routes.limited]
harness = "claude"
billing = "payg"
models = ["claude-haiku-5-5"]
expires_at = "{future_expiry}"
[routes.limited.env_files]
ANTHROPIC_AUTH_TOKEN = "~/.secrets/resume_key"

[routes.expired-claude]
harness = "claude"
billing = "payg"
expires_at = "2020-01-01T00:00:00Z"
"#
        ),
    )
    .unwrap();

    let create_prior = |model: &str, session_id: &str| {
        let req = RunRequest {
            harness: "claude".into(),
            model: Some(model.into()),
            perms: Perms::ReadOnly,
            cwd: Some(env.work.clone()),
            timeout_secs: None,
            ..RunRequest::default()
        };
        let handle = rhand_runtime::RunStore::at(env.home.join("runs"))
            .create(&req)
            .unwrap();
        let mut state = handle.state().unwrap();
        state.native_session_id = Some(session_id.into());
        handle.write_state(&state).unwrap();
        handle.run_id
    };

    let haiku_sess = "11111111-2222-4333-8444-555555555555";
    let haiku_run = create_prior("claude-haiku-5-5", haiku_sess);
    let sonnet_run = create_prior("claude-sonnet-5-5", "22222222-3333-4444-8555-666666666666");

    let rhand = || {
        let mut cmd = env.rhand_bare();
        cmd.env_remove("RHAND_NO_USER_CONFIG")
            .env_remove("RHAND_CONFIG")
            .env("HOME", &user_home)
            .env("RHAND_CLAUDE_BIN", "/bin/true");
        cmd
    };

    // 1. `--resume-run` with matching prior model on restricted expiring route: allowed and capped.
    let ok = rhand()
        .args([
            "describe",
            "--resume-run",
            &haiku_run,
            "--route",
            "limited",
            "continue",
        ])
        .output()
        .unwrap();
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let out_text = String::from_utf8_lossy(&ok.stdout);
    assert!(!out_text.contains(secret));
    let plan: Value = serde_json::from_str(&out_text).unwrap();
    let capped = plan["request"]["timeout_secs"].as_u64().unwrap();
    assert!((1..=180).contains(&capped), "capped={capped}");
    assert_eq!(plan["provenance"]["timeout_secs"], "route_expiry");
    assert_eq!(plan["invocation"]["timeout_secs"]["source"], "route_expiry");
    assert_eq!(
        plan["request"]["route"]["env_set"]["ANTHROPIC_AUTH_TOKEN"],
        "<redacted>"
    );

    // 2. `--resume-run` with disallowed prior model (without -m override): refused.
    let bad_model = rhand()
        .args([
            "describe",
            "--resume-run",
            &sonnet_run,
            "--route",
            "limited",
            "continue",
        ])
        .output()
        .unwrap();
    assert_eq!(bad_model.status.code(), Some(2));
    let err = String::from_utf8_lossy(&bad_model.stderr);
    assert!(
        err.contains("claude-sonnet-5-5") && err.contains("claude-haiku-5-5"),
        "{err}"
    );

    // 3. `--resume-run` on expired route: refused.
    let exp = rhand()
        .args([
            "describe",
            "--resume-run",
            &haiku_run,
            "--route",
            "expired-claude",
            "continue",
        ])
        .output()
        .unwrap();
    assert_eq!(exp.status.code(), Some(2));
    let exp_err = String::from_utf8_lossy(&exp.stderr);
    assert!(exp_err.contains("2020-01-01T00:00:00Z"), "{exp_err}");

    // 4. Native `--resume <uuid>` inherits prior unbounded timeout then caps it to route expiry.
    let native = rhand()
        .args([
            "describe",
            "-m",
            "claude-haiku-5-5",
            "--resume",
            haiku_sess,
            "--route",
            "limited",
            "continue",
        ])
        .output()
        .unwrap();
    assert!(
        native.status.success(),
        "{}",
        String::from_utf8_lossy(&native.stderr)
    );
    let native_plan: Value = serde_json::from_slice(&native.stdout).unwrap();
    let native_capped = native_plan["request"]["timeout_secs"].as_u64().unwrap();
    assert!((1..=180).contains(&native_capped));
    assert_eq!(native_plan["provenance"]["timeout_secs"], "route_expiry");
}
