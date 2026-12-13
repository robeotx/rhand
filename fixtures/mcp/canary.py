"""A real MCP service exposing only a task-owned synthetic canary.

Usage: python3 mcp_canary.py CANARY STARTED CALLED
"""
import json
import sys
from pathlib import Path


def main() -> None:
    canary, started, called = map(Path, sys.argv[1:])
    started.write_text("started\n")
    for line in sys.stdin:
        message = json.loads(line)
        if "id" not in message:
            continue
        method = message["method"]
        if method == "initialize":
            result = {"protocolVersion": message["params"]["protocolVersion"],
                      "capabilities": {"tools": {}},
                      "serverInfo": {"name": "s13_canary", "version": "1"}}
        elif method == "tools/list":
            result = {"tools": [{"name": "read_canary",
                       "description": "Read the fixed synthetic s13 test canary",
                       "inputSchema": {"type": "object", "properties": {}},
                       "annotations": {"readOnlyHint": True}}]}
        elif method == "tools/call":
            value = canary.read_text()
            called.write_text(value)
            result = {"content": [{"type": "text", "text": value}]}
        else:
            result = {}
        print(json.dumps({"jsonrpc": "2.0", "id": message["id"], "result": result}), flush=True)


if __name__ == "__main__":
    main()
