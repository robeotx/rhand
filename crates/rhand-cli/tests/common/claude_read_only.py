"""Exercise real rhand and the installed Claude with synthetic Messages replies."""

import errno
import http.server
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile
import threading

ALLOWED = {"Bash", "Read", "Glob", "Grep"}
TOOL_ARG = "--tools=Bash,Read,Glob,Grep"
PROMPT = "Read the synthetic input for this offline test."
SENTINEL = "rhand-offline-review-input"


def run(args, env, cwd, prompt=None, expected=0):
    proc = subprocess.run(
        args, env=env, cwd=cwd, capture_output=True, text=True, timeout=25,
        stdin=subprocess.DEVNULL if prompt is None else None, input=prompt,
    )
    assert proc.returncode == expected, (args, proc.stdout, proc.stderr)
    return proc.stdout


def events(model, content):
    block = {**content}
    if block["type"] == "tool_use":
        delta = {"type": "input_json_delta", "partial_json": json.dumps(block["input"])}
        block["input"] = {}
    else:
        delta = {"type": "text_delta", "text": block["text"]}
        block["text"] = ""
    rows = [
        ("message_start", {"message": {
            "id": "msg_offline", "type": "message", "role": "assistant", "model": model,
            "content": [], "stop_reason": None, "stop_sequence": None,
            "usage": {"input_tokens": 10, "output_tokens": 0},
        }}),
        ("content_block_start", {"index": 0, "content_block": block}),
        ("content_block_delta", {"index": 0, "delta": delta}),
        ("content_block_stop", {"index": 0}),
        ("message_delta", {
            "delta": {"stop_reason": "tool_use" if "name" in block else "end_turn",
                      "stop_sequence": None},
            "usage": {"output_tokens": 5},
        }),
        ("message_stop", {}),
    ]
    return "".join(f"event: {kind}\ndata: {json.dumps({'type': kind, **data})}\n\n"
                   for kind, data in rows).encode()


def tool_use(name, args):
    return {"type": "tool_use", "id": f"toolu_{name}", "name": name, "input": args}


def catalog(native, requests):
    lines = [json.loads(line) for line in native.splitlines()]
    init = [row["tools"] for row in lines
            if row.get("type") == "system" and row.get("subtype") == "init"]
    assert len(init) == 1 and requests, (init, len(requests))
    offered = [set(init[0])]
    for body in requests:
        names = {tool.get("name", tool.get("type")) for tool in body.get("tools", [])}
        # Claude advertises deferred tools in a system reminder in the user message.
        def look_for_deferred(value):
            if isinstance(value, dict):
                for key, item in value.items():
                    if key in {"defer_loading", "deferred_tools", "tool_search"} and item:
                        names.add(f"<{key}>")
                    if key not in {"description", "input_schema"}:
                        look_for_deferred(item)
            elif isinstance(value, list):
                for item in value:
                    look_for_deferred(item)
            elif isinstance(value, str) and "following deferred tools" in value.lower():
                names.add("<deferred tool catalog>")
                names.update(line for line in value.splitlines() if line.isidentifier())
        look_for_deferred(body)
        offered.append(names)
    return offered


def has_only(offered, allowed):
    return all(names <= allowed for names in offered)


def inside(host_netns):
    assert os.readlink("/proc/self/ns/net") != host_netns
    assert [name for _, name in socket.if_nameindex()] == ["lo"]
    with socket.socket() as sock:
        sock.settimeout(1)
        assert sock.connect_ex(("192.0.2.1", 443)) == errno.ENETUNREACH
    assert not Path("/home").exists()
    root = Path("/test")
    home = root / "home"
    config = home / "config"
    config.mkdir(parents=True)
    repo = root / "repo"
    repo.mkdir()
    seed = repo / "seed.txt"
    seed.write_text(SENTINEL + "\n")
    env = {
        "PATH": "/usr/bin:/bin", "SHELL": "/bin/bash", "LANG": "C.UTF-8",
        "HOME": str(home), "CLAUDE_CONFIG_DIR": str(config),
        "RHAND_HOME": str(root / "rhand-home"), "RHAND_NO_USER_CONFIG": "1",
        "RHAND_CLAUDE_BIN": "/native/claude", "ANTHROPIC_API_KEY": "dummy-local-key",
    }
    print(run(["/native/claude", "--version"], env, repo).strip(), flush=True)
    run(["git", "init", "--quiet"], env, repo)
    requests = []
    planned = []

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            if self.path.split("?", 1)[0] != "/v1/messages":
                self.send_error(404)
                return
            requests.append(body)
            reply = planned.pop(0) if planned else {"type": "text", "text": "offline answer"}
            payload = events(body["model"], reply)
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        env["ANTHROPIC_BASE_URL"] = f"http://127.0.0.1:{server.server_port}"
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        flags = ["-H", "claude", "-m", "claude-haiku-4-5", "--perms", "read-only"]
        try:
            def describe(label, *extra):
                plan = json.loads(run(["/native/rhand", "describe", *flags, *extra, PROMPT], env, repo))
                argv = [plan["command"]["program"], *plan["command"]["args"]]
                assert argv.count(TOOL_ARG) == 1, argv
                print(f"offline Claude {label} argv {json.dumps(argv)}", flush=True)
                return argv

            def rhand_run(*extra, native_args=()):
                trailing = ["--", *native_args] if native_args else []
                result = json.loads(run(
                    ["/native/rhand", "run", *flags, "--json", *extra, PROMPT, *trailing], env, repo,
                ))
                assert result["status"] == "succeeded", result
                return (Path(result["run_dir"]) / "stdout.native").read_text(), result

            control = describe("new")
            control.remove(TOOL_ARG)
            without_limit = catalog(run(control, env, repo, PROMPT), requests)
            assert not has_only(without_limit, ALLOWED), without_limit
            assert any("<deferred tool catalog>" in names for names in without_limit), without_limit
            extras = set.union(*without_limit) - ALLOWED
            print(f"offline Claude control extras {sorted(extras)}", flush=True)

            # Prove the assertion detects a single reintroduced tool, rather than only the defaults.
            extra = next(name for name in ("WebSearch", "Edit", "Write") if name in extras)
            requests.clear()
            widened = describe("positive-control")
            widened[widened.index(TOOL_ARG)] += f",{extra}"
            widened_offered = catalog(run(widened, env, repo, PROMPT), requests)
            assert not has_only(widened_offered, ALLOWED), widened_offered
            assert set.union(*widened_offered) - ALLOWED == {extra}, widened_offered
            print(f"offline Claude guard rejects one reintroduced tool {extra}", flush=True)

            requests.clear()
            planned.extend([
                tool_use("Read", {"file_path": str(seed)}),
                tool_use("Bash", {"command": "cat seed.txt", "description": "Read a synthetic file"}),
            ])
            native, result = rhand_run()
            observed = catalog(native, requests)
            assert len(requests) == 3 and all(names == ALLOWED for names in observed), observed
            returned = {
                block["tool_use_id"] for body in requests for message in body["messages"]
                for block in message["content"] if isinstance(block, dict)
                and block.get("type") == "tool_result" and SENTINEL in json.dumps(block["content"])
            }
            assert returned == {"toolu_Read", "toolu_Bash"}, returned

            describe("resumed", "--resume", result["native_session_id"])
            describe("mailbox", "--mailbox")
            describe("allow-mcp", "--allow-mcp")
            requests.clear()
            native, _ = rhand_run("--allow-mcp")
            assert catalog(native, requests) == [ALLOWED, ALLOWED]

            for args, tools in [
                (["--restricted", "--tools", "Read,Glob,Grep", "--max-budget-usd", "12"],
                 {"Read", "Glob", "Grep"}),
                (["--tools", ""], set()),
            ]:
                requests.clear()
                native, _ = rhand_run(native_args=args)
                assert catalog(native, requests) == [tools, tools]

            requests.clear()
            for subcommand, expected in [("run", 1), ("describe", 2)]:
                output = json.loads(run([
                    "/native/rhand", subcommand, *flags, "--json", PROMPT, "--",
                    "--tools=Read,WebSearch",
                ], env, repo, expected=expected))
                failure = output["failure"] if subcommand == "run" else next(
                    check["failure"] for check in output["checks"] if check.get("failure")
                )
                assert failure["class"] == "invalid_request", failure
                assert failure["native_code"] == "read_only_args", failure
            assert not requests, requests

            requests.clear()
            schema = root / "schema.json"
            schema.write_text('{"type":"object","properties":{"answer":{"type":"string"}},"required":["answer"]}')
            planned.append(tool_use("StructuredOutput", {"answer": "offline structured"}))
            native, result = rhand_run("--schema", str(schema))
            assert result["structured_output"] == {"answer": "offline structured"}, result
            assert catalog(native, requests) == [ALLOWED | {"StructuredOutput"}] * 2
        finally:
            server.shutdown()
            thread.join()


def outer(rhand):
    binaries = {name: shutil.which(name) for name in ("claude", "bwrap", "git")}
    missing = [name for name, path in binaries.items() if path is None]
    if missing:
        print(f"SKIP offline Claude tool check: missing {', '.join(missing)}", file=sys.stderr)
        return
    with tempfile.TemporaryDirectory(prefix="rhand-claude-offline-") as root:
        subprocess.run([
            binaries["bwrap"], "--die-with-parent", "--unshare-net", "--unshare-pid", "--clearenv",
            "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin",
            "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64",
            "--proc", "/proc", "--dev", "/dev", "--dir", "/etc", "--dir", "/tmp",
            "--ro-bind", str(Path(binaries["claude"]).resolve()), "/native/claude",
            "--ro-bind", str(Path(rhand).resolve()), "/native/rhand",
            "--ro-bind", str(Path(__file__).resolve()), "/probe.py",
            "--bind", root, "/test", "--chdir", "/test", "--",
            "/usr/bin/python3", "/probe.py", "--inside", os.readlink("/proc/self/ns/net"),
        ], env={"PATH": "/usr/bin:/bin"}, stdin=subprocess.DEVNULL, check=True, timeout=100)


if __name__ == "__main__":
    if sys.argv[1] == "--inside":
        inside(sys.argv[2])
    else:
        outer(sys.argv[1])
