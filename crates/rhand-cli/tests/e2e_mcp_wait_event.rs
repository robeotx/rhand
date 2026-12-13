//! Real stdio MCP, local file and command predicates; no model calls or mock backend.
mod common;
use common::{rhand_bin, TestEnv};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

struct Mcp {
    child: Child,
    input: Option<ChildStdin>,
    replies: Receiver<Value>,
}
impl Mcp {
    fn start(env: &TestEnv, ceiling: Option<&str>) -> Self {
        let mut cmd = Command::new(rhand_bin());
        cmd.arg("mcp")
            .current_dir(&env.work)
            .env("RHAND_HOME", &env.home)
            .env("RHAND_NO_USER_CONFIG", "1")
            .env_remove("RHAND_HOST")
            .env_remove("RHAND_RUNS_DIR")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(c) = ceiling {
            cmd.args(["--max-perms", c]);
        }
        if let Some(c) = &env.config {
            cmd.env_remove("RHAND_NO_USER_CONFIG")
                .env("RHAND_CONFIG", c);
        }
        let mut child = cmd.spawn().unwrap();
        let input = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let (tx, replies) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if tx
                    .send(serde_json::from_str(&line.unwrap()).unwrap())
                    .is_err()
                {
                    break;
                }
            }
        });
        Self {
            child,
            input,
            replies,
        }
    }
    fn send(&mut self, id: u64, method: &str, params: Value) {
        writeln!(
            self.input.as_mut().unwrap(),
            "{}",
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
        )
        .unwrap();
    }
    fn event(&mut self, id: u64, args: Value) {
        self.send(
            id,
            "tools/call",
            json!({"name":"rhand_wait","arguments":args}),
        );
    }
    fn reply(&self) -> Value {
        self.replies
            .recv_timeout(Duration::from_secs(20))
            .expect("server reply without blocking")
    }
}
impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn file_wait_is_concurrent_with_ping_and_catalogue_is_exact() {
    let env = TestEnv::new();
    let mut m = Mcp::start(&env, None);
    m.event(1, json!({"event":{"schema":"rhand.wait_condition/v1","kind":"file","path":"ready"},"wait_secs":5}));
    m.send(2, "ping", json!({}));
    assert_eq!(m.reply()["id"], 2);
    env.write("work/ready", "durable external event");
    let response = m.reply();
    assert_eq!(response["id"], 1);
    assert_eq!(response["result"]["isError"], false);
    assert_eq!(response["result"]["structuredContent"]["outcome"], "ready");
    let text: Value =
        serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(text, response["result"]["structuredContent"]);
    m.event(4, json!({"event":{"schema":"rhand.wait_condition/v1","kind":"file","path":"missing"},"wait_secs":1}));
    let not_ready = m.reply();
    assert_eq!(not_ready["result"]["isError"], false);
    assert_eq!(
        not_ready["result"]["structuredContent"]["outcome"],
        "not_ready"
    );
    for invalid in [
        json!({"event":{"schema":"rhand.wait_condition/v1","kind":"file","path":"missing"},"mail":false}),
        json!({"event":{"schema":"rhand.wait_condition/v1","kind":"file","path":"missing"},"wait_secs":0}),
        json!({"event":{"schema":"rhand.wait_condition/v1","kind":"file","path":"missing"},"run_id":"some-run"}),
        json!({"event":{"schema":"rhand.wait_condition/v1","kind":"file","path":"missing","unknown":true}}),
    ] {
        m.event(5, invalid);
        let error = m.reply();
        assert_eq!(error["result"]["isError"], true);
        assert_eq!(
            error["result"]["structuredContent"]["error"]["code"],
            "invalid_request"
        );
    }

    m.send(3, "tools/list", json!({}));
    let r = m.reply();
    let tool = r["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["name"] == "rhand_wait")
        .unwrap();
    let schema = &tool["inputSchema"];
    let published = serde_json::to_string(schema).unwrap();
    assert!(
        published.contains("64 KiB (65,536 bytes)") && published.contains("enforced at runtime")
    );
    let validator = jsonschema::validator_for(schema).unwrap();
    assert!(validator.is_valid(&json!({"run_id":"x","wait_secs":0})));
    assert!(validator.is_valid(&json!({"event":{"schema":"rhand.wait_condition/v1","kind":"file","path":"x"},"wait_secs":1})));
    for (argv, expected) in [
        (json!([""]), false),
        (json!(["/bin/true", "\u{0}"]), false),
        (json!(["/bin/true", ""]), true),
        (json!(vec!["x"; 1024]), true),
        (json!(vec!["x"; 1025]), false),
    ] {
        let event = json!({"schema":"rhand.wait_condition/v1","kind":"command","argv":argv});
        let args = json!({"event":event,"wait_secs":1});
        assert_eq!(validator.is_valid(&args), expected, "catalogue: {args}");
        assert_eq!(
            rhand_runtime::wait_event::parse_condition(event).is_ok(),
            expected
        );
        if !expected {
            m.event(6, args);
            assert_eq!(
                m.reply()["result"]["structuredContent"]["error"]["code"],
                "invalid_request"
            );
        }
    }
    for invalid in [
        json!({}),
        json!({"run_id":"x","event":{}}),
        json!({"event":{"schema":"rhand.wait_condition/v1","kind":"file","path":"x"},"wait_secs":0}),
        json!({"event":{"schema":"rhand.wait_condition/v1","kind":"file","path":"x"},"mail":false}),
    ] {
        assert!(!validator.is_valid(&invalid), "{invalid}");
    }
}

#[test]
fn command_ceiling_refuses_before_spawn_and_yolo_runs_exact_command() {
    let mut env = TestEnv::new();
    // Trusted project configuration cannot raise the MCP operator ceiling.
    env.write("work/.rhand.toml", "[mcp]\nmax_perms = 'yolo'\n");
    let event = json!({"schema":"rhand.wait_condition/v1","kind":"command","argv":["/bin/sh","-c","echo executed >> marker"]});
    for ceiling in [None, Some("read-only")] {
        let mut m = Mcp::start(&env, ceiling);
        m.event(1, json!({"event":event,"wait_secs":2}));
        let r = m.reply();
        let result = &r["result"];
        assert_eq!(result["isError"], true);
        assert_eq!(result["structuredContent"]["error"]["code"], "refused");
        assert_eq!(
            result["structuredContent"]["error"]["ceiling"],
            ceiling.unwrap_or("workspace-write")
        );
        assert!(!env.work.join("marker").exists());
        for (key, value) in [
            ("perms", json!("yolo")),
            ("env", json!({})),
            ("extra_args", json!([])),
        ] {
            let mut args = json!({"event":event});
            args[key] = value;
            m.event(2, args);
            let r = m.reply();
            assert_eq!(
                r["result"]["structuredContent"]["error"]["code"],
                "invalid_request"
            );
            assert!(!env.work.join("marker").exists());
        }
        env.write("work/existing", "content");
        m.event(
            3,
            json!({"event":{"schema":"rhand.wait_condition/v1","kind":"file","path":"existing"}}),
        );
        assert_eq!(m.reply()["result"]["structuredContent"]["outcome"], "ready");
    }
    for user_config in [false, true] {
        if user_config {
            env.with_config("[mcp]\nmax_perms = 'yolo'\n");
        }
        let mut m = Mcp::start(&env, if user_config { None } else { Some("yolo") });
        m.event(1, json!({"event":event,"wait_secs":2}));
        let r = m.reply();
        assert_eq!(r["result"]["isError"], false, "{r}");
        assert_eq!(r["result"]["structuredContent"]["outcome"], "ready");
    }
    assert_eq!(
        std::fs::read_to_string(env.work.join("marker")).unwrap(),
        "executed\nexecuted\n"
    );
}

#[test]
fn eof_aborts_wait_and_kills_the_predicate_group() {
    let env = TestEnv::new();
    let mut m = Mcp::start(&env, Some("yolo"));
    // First check uses four seconds of EOF grace; second check must be aborted before its 10s budget.
    let script = "if [ ! -f first ]; then echo first > first; sleep 4; exit 1; fi; trap '' TERM; sleep 300 & echo $$ > group; echo $! > descendant; wait";
    m.event(1,json!({"event":{"schema":"rhand.wait_condition/v1","kind":"command","argv":["/bin/sh","-c",script]},"wait_secs":60}));
    let until = Instant::now() + Duration::from_secs(5);
    while !env.work.join("first").exists() {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(20));
    }
    m.send(2, "ping", json!({}));
    let ping = m
        .replies
        .recv_timeout(Duration::from_secs(1))
        .expect("pending command must not block ping");
    assert_eq!(ping["id"], 2);
    let started = Instant::now();
    drop(m.input.take());
    let until = Instant::now() + Duration::from_secs(15);
    while m.child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < until, "EOF abort never finished");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        started.elapsed() >= Duration::from_secs(9),
        "must exercise EOF abort, not natural completion"
    );
    assert!(started.elapsed() < Duration::from_secs(13));
    let pgid: u32 = std::fs::read_to_string(env.work.join("group"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let until = Instant::now() + Duration::from_secs(4);
    while !rhand_runtime::store::group_members(pgid).is_empty() {
        assert!(Instant::now() < until, "predicate survived future abort");
        std::thread::sleep(Duration::from_millis(20));
    }
    use std::io::Read;
    let mut stderr = String::new();
    m.child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(
        stderr.contains("stdin closed with requests still running"),
        "{stderr}"
    );
}
