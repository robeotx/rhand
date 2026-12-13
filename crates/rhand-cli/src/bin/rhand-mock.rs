//! rhand-mock: a scriptable fake harness for deterministic E2E tests.
//! Use cases: TERM-ignoring trees, setsid escapes, pid reuse, provider-side failures that cannot be produced on demand.
//! Scenario schema: docs/ARCHITECTURE.md section 7.

use serde_json::{json, Map, Value};
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Env values are recorded only for names the scenario opts into (`record_env_values`: exact
/// names or trailing-`*` prefixes). Everything else is `"<set>"`, so an ambient secret with an
/// innocuous name can never reach a record file. A name denylist cannot be complete.
fn env_value_allowed(key: &str, allow: &[String]) -> bool {
    allow.iter().any(|a| match a.strip_suffix('*') {
        Some(prefix) => key.starts_with(prefix),
        None => key == a,
    })
}

fn die(msg: &str, code: i32) -> ! {
    eprintln!("rhand-mock: {msg}");
    std::process::exit(code);
}

fn main() {
    let argv: Vec<String> = std::env::args().collect();
    if argv.iter().skip(1).any(|a| a == "--version") {
        println!("rhand-mock 0.1.0 (scenario-driven fake harness)");
        version_hang();
        return;
    }
    let scenario_path = match std::env::var("RHAND_MOCK_SCENARIO") {
        Ok(p) if !p.is_empty() => PathBuf::from(p),
        _ => die(
            "RHAND_MOCK_SCENARIO is not set. Set it to the path of a scenario JSON file, e.g. \
             {\"stdout_lines\": [\"hello\"], \"exit_code\": 0}. See docs/ARCHITECTURE.md section 7.",
            64,
        ),
    };
    let text = std::fs::read_to_string(&scenario_path).unwrap_or_else(|e| {
        die(
            &format!("cannot read scenario {}: {e}", scenario_path.display()),
            64,
        )
    });
    let sc: Value = serde_json::from_str(&text).unwrap_or_else(|e| {
        die(
            &format!("invalid scenario JSON {}: {e}", scenario_path.display()),
            64,
        )
    });
    let scenario_dir = scenario_path.parent().unwrap_or(Path::new("."));

    // Read all stdin first (the supervisor writes the prompt then closes).
    let mut stdin_buf = String::new();
    if !std::io::stdin().is_terminal() {
        let mut bytes = Vec::new();
        let _ = std::io::stdin().read_to_end(&mut bytes);
        stdin_buf = String::from_utf8_lossy(&bytes).into_owned();
    }

    let mut record = Map::new();
    record.insert("argv".into(), json!(argv));
    record.insert("stdin".into(), json!(stdin_buf));
    record.insert(
        "cwd".into(),
        json!(std::env::current_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_default()),
    );
    let allow: Vec<String> = sc
        .get("record_env_values")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let env: Map<String, Value> = std::env::vars()
        .map(|(k, v)| {
            let val = if env_value_allowed(&k, &allow) {
                v
            } else {
                "<set>".to_string()
            };
            (k, Value::String(val))
        })
        .collect();
    record.insert("env".into(), Value::Object(env));

    let record_to = sc
        .get("record_to")
        .and_then(Value::as_str)
        .map(PathBuf::from);
    // Spawn the grandchild before the first record write so grandchild_pid is included.
    let mut _grandchild = None;
    if let Some(secs) = sc
        .get("spawn_grandchild_sleep_secs")
        .and_then(Value::as_u64)
    {
        match std::process::Command::new("sleep")
            .arg(secs.to_string())
            .spawn()
        {
            Ok(c) => {
                record.insert("grandchild_pid".into(), json!(c.id()));
                _grandchild = Some(c);
            }
            Err(e) => die(&format!("cannot spawn grandchild sleep: {e}"), 70),
        }
    }
    // A grandchild in its own session (escapes killpg of the harness group): `setsid sleep N`.
    if let Some(secs) = sc
        .get("spawn_setsid_grandchild_sleep_secs")
        .and_then(Value::as_u64)
    {
        match std::process::Command::new("setsid")
            .arg("sleep")
            .arg(secs.to_string())
            .spawn()
        {
            Ok(c) => {
                record.insert("setsid_grandchild_pid".into(), json!(c.id()));
            }
            Err(e) => die(&format!("cannot spawn setsid grandchild: {e}"), 70),
        }
    }
    if let Some(path) = &record_to {
        write_atomic(path, &Value::Object(record).to_string());
    }

    let delay = Duration::from_millis(sc.get("line_delay_ms").and_then(Value::as_u64).unwrap_or(0));
    let mut out = std::io::stdout();
    let mut emit = |line: &str| {
        // Ignore broken pipe: the supervisor may have killed/closed us.
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
    };
    if let Some(f) = sc.get("stdout_file").and_then(Value::as_str) {
        let p = if Path::new(f).is_absolute() {
            PathBuf::from(f)
        } else {
            scenario_dir.join(f)
        };
        let content = std::fs::read_to_string(&p)
            .unwrap_or_else(|e| die(&format!("cannot read stdout_file {}: {e}", p.display()), 64));
        for line in content.lines() {
            emit(line);
        }
    }
    if let Some(lines) = sc.get("stdout_lines").and_then(Value::as_array) {
        for l in lines {
            emit(
                &l.as_str()
                    .map(String::from)
                    .unwrap_or_else(|| l.to_string()),
            );
        }
    }
    if let Some(lines) = sc.get("stderr_lines").and_then(Value::as_array) {
        let mut err = std::io::stderr();
        for l in lines {
            let s = l
                .as_str()
                .map(String::from)
                .unwrap_or_else(|| l.to_string());
            let _ = writeln!(err, "{s}");
            let _ = err.flush();
        }
    }

    let hang = sc.get("hang_secs").and_then(Value::as_u64).unwrap_or(0);
    if hang > 0 {
        std::thread::sleep(Duration::from_secs(hang));
    }
    std::process::exit(sc.get("exit_code").and_then(Value::as_i64).unwrap_or(0) as i32);
}

/// Version-probe knobs: `version_grandchild_pid_to` spawns a same-group
/// `sleep 120` grandchild and writes its pid there; `version_hang_secs` then keeps
/// the probe alive. Silently off when no scenario is set (plain `--version`).
fn version_hang() {
    use std::io::Write;
    let Some(sc) = std::env::var("RHAND_MOCK_SCENARIO")
        .ok()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    else {
        return;
    };
    let _ = std::io::stdout().flush();
    if let Some(to) = sc.get("version_grandchild_pid_to").and_then(Value::as_str) {
        match std::process::Command::new("sleep").arg("120").spawn() {
            Ok(c) => write_atomic(Path::new(to), &c.id().to_string()),
            Err(e) => die(&format!("cannot spawn version grandchild sleep: {e}"), 70),
        }
    }
    if let Some(secs) = sc.get("version_hang_secs").and_then(Value::as_u64) {
        std::thread::sleep(Duration::from_secs(secs));
    }
}

fn write_atomic(path: &Path, content: &str) {
    let tmp = path.with_extension("tmp-rhand-mock");
    if let Err(e) = std::fs::write(&tmp, content).and_then(|_| std::fs::rename(&tmp, path)) {
        die(
            &format!("cannot write record_to {}: {e}", path.display()),
            70,
        );
    }
}
