# derived incident replay

Derived read-only from run `capture-ebbb9c49`, `stdout.native`
lines **1, 5, 11, 13, 304, 318, 346, 2671, 2847, 2852**, in that order.
Original harness: Codex 0.166.0. The original evidence was not changed.

The JSON-RPC response ids, method names, thread/turn/root-turn ids, final item id,
phase, status and ordering are retained. Response configuration, timestamps,
turn item arrays and all unrelated records are omitted. All free-text payloads
are removed; the child answer is `synthetic child answer`. Usage is synthetic
(input 10, cached 1, output 2). No prompts, reasoning, file contents, command
output or personal text are retained. The parent has no terminal in the source.
This is a minimized derived fixture, not a full native capture.
