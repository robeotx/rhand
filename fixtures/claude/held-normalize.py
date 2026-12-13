#!/usr/bin/env python3 -I
"""Build fixtures/claude/held-*.wire.ndjson from the private lossless captures.

Usage: held-normalize.py <wire-dir> <out-dir>
  <wire-dir> = private lossless capture directory (never published)

Every normalization is explicit and listed in fixtures/claude/README.md "Held wire fixtures".
Output line shape: {"src": <1-based line in the raw capture>, "t": <secs>, "dir": "in|out|cls|ext",
"rec": <native record>}  (or "note": "<text>" for cls/ext lines). `src` is kept so tests and
DESIGN 2.3 can cite raw-log line numbers even though dropped hook records leave gaps.
"""
import json
import re
import sys
from pathlib import Path

CAPTURES = {
    "q1-claude-uuid-no-tool.raw.log": "held-q1-queue-two-turns.wire.ndjson",
    "q2-claude-uuid-mid-turn-steer.raw.log": "held-q2-steer-mid-tool.wire.ndjson",
    "b-p1-claude-steer-no-uuid.raw.log": "held-p1-steer-no-uuid.wire.ndjson",
    "b-p2-claude-interrupt.raw.log": "held-p2-interrupt.wire.ndjson",
}
UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
HOME = re.compile(r"/(?:home|Users)/[^\"\s\\]*")
TMPCC = re.compile(r"/tmp/claude-\d+[^\"\s\\]*")
PLACEHOLDER_CWD = "/tmp/rhand-fixture/work"
INIT_BULK = {  # tool/skill/agent inventories and host paths: not needed by any assertion
    "tools": [], "slash_commands": [], "terminal_slash_commands": [], "agents": [],
    "skills": [], "plugins": [], "capabilities": [], "memory_paths": {},
    "messaging_socket_path": "/tmp/rhand-fixture/cc.sock",
}


class Norm:
    def __init__(self, keep_uuids):
        self.keep = set(keep_uuids)
        self.maps = {}

    def _alias(self, kind, raw, fmt):
        m = self.maps.setdefault(kind, {})
        if raw not in m:
            m[raw] = fmt.format(len(m) + 1)
        return m[raw]

    def string(self, s):
        s = HOME.sub(PLACEHOLDER_CWD, s)
        s = TMPCC.sub("/tmp/claude-uid/work", s)
        s = UUID.sub(lambda m: m.group(0) if m.group(0) in self.keep
                     else self._alias("uuid", m.group(0), "00000000-0000-4000-8000-{:012d}"), s)
        s = re.sub(r"msg_[0-9A-Za-z]+", lambda m: self._alias("msg", m.group(0), "msg_{:04d}"), s)
        s = re.sub(r"toolu_[0-9A-Za-z]+", lambda m: self._alias("tool", m.group(0), "toolu_{:04d}"), s)
        return s

    def walk(self, v, key=None):
        if isinstance(v, dict):
            out = {}
            for k, x in v.items():
                if k == "signature" and isinstance(x, str):
                    out[k] = "SIG"
                elif k == "timestamp" and isinstance(x, str):
                    out[k] = "2026-10-23T00:00:00.000Z"
                elif k in ("task_id",) and isinstance(x, str):
                    out[k] = self._alias("task", x, "task-{}")
                elif k in ("run_id",) and isinstance(x, str):
                    out[k] = self._alias("run", x, "run-{}")
                elif k == "output_file" and isinstance(x, str) and x:
                    out[k] = "/tmp/claude-uid/work/tasks/out"
                else:
                    out[k] = self.walk(x, k)
            return out
        if isinstance(v, list):
            return [self.walk(x) for x in v]
        if isinstance(v, str):
            return self.string(v)
        return v


def convert(src: Path, dst: Path) -> dict:
    rows = []
    for no, line in enumerate(src.read_text().splitlines(), 1):
        parts = line.split(None, 2)
        t, kind = float(parts[0]), parts[1]
        rest = parts[2] if len(parts) > 2 else ""
        rows.append((no, t, kind, rest))
    keep = set()
    for _, _, kind, rest in rows:
        if kind == "IN":
            u = json.loads(rest).get("uuid")
            if u:
                keep.add(u)
    norm = Norm(keep)
    out, dropped = [], 0
    for no, t, kind, rest in rows:
        if kind in ("CLS", "EXT"):
            out.append({"src": no, "t": t, "dir": kind.lower(), "note": rest})
            continue
        rec = json.loads(rest)  # lossless: every record must parse
        if kind == "OUT" and rec.get("type") == "system" and str(rec.get("subtype", "")).startswith("hook_"):
            dropped += 1
            continue
        if kind == "OUT" and rec.get("type") == "system" and rec.get("subtype") == "init":
            rec.update(INIT_BULK)
            rec["cwd"] = rec["original_cwd"] = PLACEHOLDER_CWD
        out.append({"src": no, "t": t, "dir": kind.lower(), "rec": norm.walk(rec)})
    dst.write_text("".join(json.dumps(r, separators=(",", ":")) + "\n" for r in out))
    return {"raw_lines": len(rows), "kept": len(out), "hook_records_dropped": dropped}


if __name__ == "__main__":
    wire, outdir = Path(sys.argv[1]), Path(sys.argv[2])
    for raw, name in CAPTURES.items():
        print(name, convert(wire / raw, outdir / name))
