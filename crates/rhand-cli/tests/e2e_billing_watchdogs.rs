//! E2E: honest billing fields, --require-billing refusal before spawn, first-event
//! watchdog, `rhand schema`, `rhand guide`. Real `rhand` binary + rhand-mock.

mod common;

use common::TestEnv;
use serde_json::{json, Value};

const SID: &str = "33333333-4444-4555-8666-777777777777";

fn claude_ok(text: &str) -> Vec<String> {
    vec![
        json!({"type":"system","subtype":"init","session_id":SID,"model":"claude-haiku-4-5-20251001","apiKeySource":"none"}).to_string(),
        json!({"type":"assistant","session_id":SID,"message":{"id":"m1","type":"message","role":"assistant",
               "model":"claude-haiku-4-5-20251001","content":[{"type":"text","text":text}]}}).to_string(),
        json!({"type":"result","subtype":"success","is_error":false,"result":text,"session_id":SID,
               "num_turns":1,"duration_ms":5,"usage":{"input_tokens":1,"output_tokens":1}}).to_string(),
    ]
}

fn json_run(
    env: &TestEnv,
    sc: &std::path::Path,
    extra: &[&str],
    api_key: bool,
) -> (Value, std::process::Output) {
    let mut cmd = env.rhand("claude", sc);
    if api_key {
        cmd.env("ANTHROPIC_API_KEY", "sk-test-not-real");
    }
    let out = cmd
        .args(["run", "-H", "claude", "--json"])
        .args(extra)
        .arg("hi")
        .output()
        .unwrap();
    (common::parse_json(&out.stdout), out)
}

#[test]
fn billing_fields_are_honest_with_and_without_a_route() {
    let env = TestEnv::new();
    let sc = env.scenario(
        "ok",
        json!({"stdout_lines": claude_ok("hi"), "exit_code": 0}),
    );

    // No route: verdict rests on native evidence (or nothing), never on a guess; a note explains it.
    let (r, out) = json_run(&env, &sc, &[], false);
    assert_eq!(out.status.code(), Some(0), "{r}");
    let route = &r["route"];
    let basis = route["billing_basis"].as_str().unwrap_or_default();
    assert!(basis == "evidence" || basis == "none", "{route}");
    assert!(
        route["billing_note"]
            .as_str()
            .is_some_and(|n| !n.is_empty()),
        "{route}"
    );

    // Declared subscription route.
    let (r, out) = json_run(&env, &sc, &["--route", "claude-subscription"], false);
    assert_eq!(out.status.code(), Some(0), "{r}");
    assert_eq!(
        r["route"]["effective_billing"], "subscription",
        "{}",
        r["route"]
    );
    assert!(
        r["route"]["billing_basis"]
            .as_str()
            .unwrap()
            .contains("declared"),
        "{}",
        r["route"]
    );

    // Ambient ANTHROPIC_API_KEY without a stripping route: named as a conflict and warned about.
    let (r, out) = json_run(&env, &sc, &[], true);
    assert_eq!(out.status.code(), Some(0), "{r}");
    let conflicts: Vec<&str> = r["route"]["conflicts"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    assert!(conflicts.contains(&"ANTHROPIC_API_KEY"), "{}", r["route"]);
    let warned = r["warnings"].as_array().is_some_and(|w| {
        w.iter()
            .any(|w| w.as_str().unwrap_or("").contains("ANTHROPIC_API_KEY"))
    });
    assert!(warned, "{}", r["warnings"]);
}

#[test]
fn require_billing_mismatch_fails_before_spawn() {
    let env = TestEnv::new();
    let rec = env.record_path("billing");
    let sc = env.scenario(
        "rb",
        json!({"stdout_lines": claude_ok("hi"), "exit_code": 0, "record_to": rec}),
    );
    let (r, out) = json_run(&env, &sc, &["--require-billing", "subscription"], true);
    assert_eq!(out.status.code(), Some(1), "{r}");
    assert_eq!(r["status"], "failed");
    assert_eq!(
        r["failure"]["class"], "billing_mismatch",
        "{}",
        r["failure"]
    );
    assert!(
        r["failure_hint"]
            .as_str()
            .unwrap_or_default()
            .starts_with("required billing could not be guaranteed: use --route"),
        "{r}"
    );
    assert!(!rec.exists(), "the mock must never have been spawned");
}

#[test]
fn muse_subscription_route_admits_billing_on_describe_and_cross_pair_refuses() {
    let env = TestEnv::new();
    // `describe` never spawns the mock; the scenario only pins RHAND_MUSE_BIN to a
    // hermetic binary. `--disable-sandbox` keeps this row on billing admission:
    // the mock is not a `muse-bin-*` install, so Muse's sandbox preflight would
    // refuse it for reasons unrelated to billing.
    let sc = env.scenario("muse-describe", json!({"stdout_lines": [], "exit_code": 0}));
    let describe = |route: Option<&str>| {
        let mut cmd = env.rhand("muse", sc.as_path());
        // An ambient pay-as-you-go key: only a route that strips it may admit.
        // The other billing-sensitive names are removed for hermeticity; the
        // route deliberately does not strip them (they do not switch billing).
        cmd.env("META_API_KEY", "fake-payg-key")
            .env_remove("MUSE_AUTH_PATH")
            .env_remove("MUSE_CUSTOM_HEADERS")
            .args([
                "describe",
                "-c",
                "muse",
                "--require-billing",
                "subscription",
                "--disable-sandbox",
            ]);
        if let Some(route) = route {
            cmd.args(["--route", route]);
        }
        cmd.arg("hi").output().unwrap()
    };

    let out = describe(Some("muse-subscription"));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let plan = common::parse_json(&out.stdout);
    assert_eq!(plan["admission"], "allowed", "{plan}");
    assert_eq!(plan["request"]["harness"], "muse", "{plan}");
    assert_eq!(
        plan["request"]["route"]["name"], "muse-subscription",
        "{plan}"
    );
    assert_eq!(plan["route"]["declared_billing"], "subscription", "{plan}");
    let billing = plan["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "billing")
        .unwrap();
    assert_eq!(billing["status"], "allowed", "{plan}");

    // Without the stripping route the same ambient key refuses before any spawn.
    let out = describe(None);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let plan = common::parse_json(&out.stdout);
    assert_eq!(plan["admission"], "refused", "{plan}");
    let billing = plan["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "billing")
        .unwrap();
    assert_eq!(billing["status"], "refused", "{plan}");
    assert_eq!(billing["failure"]["class"], "billing_mismatch", "{plan}");

    // A cross-pair refuses at resolution, the way the other routes' cross-pairs do.
    let out = env
        .rhand("muse", &sc)
        .args([
            "describe",
            "-c",
            "muse",
            "--route",
            "claude-subscription",
            "hi",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        text.contains("claude-subscription")
            && text.contains("'claude'")
            && text.contains("'muse'"),
        "{text}"
    );
}

#[test]
fn first_event_timeout_kills_a_silent_harness() {
    let env = TestEnv::new();
    let sc = env.scenario("silent", json!({"hang_secs": 20, "exit_code": 0}));
    let t0 = std::time::Instant::now();
    let (r, out) = json_run(&env, &sc, &["--first-event-timeout", "1"], false);
    assert!(t0.elapsed().as_secs() < 15, "watchdog did not fire");
    assert_eq!(out.status.code(), Some(1), "{r}");
    assert_eq!(r["failure"]["class"], "timeout", "{}", r["failure"]);
    assert_eq!(
        r["failure"]["native_code"], "first_event",
        "{}",
        r["failure"]
    );
}

#[test]
fn schema_and_guide_print() {
    let env = TestEnv::new();
    for what in [
        "run-result",
        "event",
        "run-state",
        "transcript",
        "message",
        "wait-condition",
        "wait-event",
        "usage",
    ] {
        let out = env.rhand_bare().args(["schema", what]).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{what}");
        let v: Value =
            serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{what}: {e}"));
        assert_eq!(
            v["$id"],
            format!(
                "https://github.com/robeotx/rhand/schemas/rhand.{}/v1",
                what.replace('-', "_")
            )
        );
    }
    let out = env.rhand_bare().args(["schema", "bogus"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));

    let out = env.rhand_bare().arg("guide").output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.starts_with("# rhand agent guide") && text.contains("## 3. RunResult"),
        "{text}"
    );

    let help = env.rhand_bare().arg("--help").output().unwrap();
    let help = String::from_utf8_lossy(&help.stdout);
    assert!(
        help.contains("rhand guide") && help.contains("rhand schema"),
        "{help}"
    );
}
