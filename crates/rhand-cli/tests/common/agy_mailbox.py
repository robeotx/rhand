#!/usr/bin/env python3
"""Replay the ACP setup and P30 steer/cancel reply shapes through real supervisor pipes.

Setup is reduced from rhand-agy/tests/fixtures/basic.jsonl. The correlated end_turn
and cancelled replies come from 261122-p30-agy-probe/scratch/steering-repeat/wire.jsonl.
The process-exit timing and RPC errors are controlled here because the provider
cannot be made to produce those sequences on demand.
"""

import json
import os
from pathlib import Path
import sys
import time
import uuid
from typing import Any

if "--version" in sys.argv:
    print("agy ACP fixture")
    sys.exit(0)

scenario = Path("scenario").read_text()
session = str(uuid.uuid4())
active = None


def emit(**fields: Any) -> None:
    print(json.dumps({"jsonrpc": "2.0", **fields}), flush=True)


def end(prompt_id: int | str, stop: str = "end_turn") -> None:
    emit(id=prompt_id, result={"stopReason": stop})


def await_release() -> None:
    deadline = time.monotonic() + 6
    while not Path("release").exists():
        if time.monotonic() >= deadline:
            raise TimeoutError("waiting for the test to admit mailbox mail")
        time.sleep(0.01)


for line in sys.stdin:
    frame = json.loads(line)
    method = frame["method"]
    prompt_id = frame.get("id")
    if method == "initialize":
        emit(id=prompt_id, result={"protocolVersion": 1})
    elif method == "session/new":
        emit(id=prompt_id, result={"sessionId": session})
    elif method == "session/set_model":
        emit(id=prompt_id, result={})
        emit(method="session/update", params={"sessionId": session, "update": {
            "sessionUpdate": "config_option_update",
            "configOptions": [
                {"id": "model", "currentValue": "gemini-3.8-flash"},
                {"id": "thought_level", "currentValue": "low"},
            ],
        }})
    elif method == "session/cancel":
        assert active is not None and scenario == "restart"
        end(active, "cancelled")
    elif method == "session/prompt":
        text = frame["params"]["prompt"][0]["text"]
        if text == "initial":
            Path("initial-started").touch()
            await_release()
            if scenario == "exit":
                parent = os.getpid()
                if os.fork() == 0:
                    # Keep stdout open until the supervisor has reaped its direct child.
                    deadline = time.monotonic() + 5
                    while Path(f"/proc/{parent}").exists():
                        if time.monotonic() >= deadline:
                            raise TimeoutError("waiting for the supervisor to reap the ACP leader")
                        time.sleep(0.01)
                    end(prompt_id)
                sys.exit(0)
            end(prompt_id)
        elif text == "A":
            active = prompt_id
            Path("A-started").touch()
        elif text == "B":
            assert active is not None
            if scenario == "displaced":
                emit(id=active, error={"code": -32602, "message": "invalid prompt params"})
            if scenario in {"ambiguous", "secret", "malformed-code"}:
                end(active)
                error_code: int | str = -32603
                error_text = "tool backend disconnected"
                if scenario == "secret":
                    error_text += " " + os.environ["GOOGLE_API_KEY"]
                if scenario == "malformed-code":
                    error_code = os.environ["GOOGLE_API_KEY"]
                emit(id=prompt_id, error={"code": error_code, "message": error_text})
            else:
                end(prompt_id)
        else:
            raise ValueError(f"unexpected prompt {text}")
    else:
        raise ValueError(f"unexpected method {method}")
