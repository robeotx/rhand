# Muse tool lifecycle captures

Recorded Muse Code **1.4.14-R7309.1** exec envelopes. These are replay inputs, not new model calls. The native sequences are retained; ids/spans and free text are sanitized consistently. Tool arguments were not present in lifecycle records and must remain unknown in normalized events.

| Fixture | Native run and lines | Scope and sanitization |
|---|---|---|
| `shell-sandbox-failed.ndjson` | `capture-981c81ec`, lines 30–37 and 80 | Actual `pwd` failure, exit code, loopback error and completed native turn; description and final answer replaced. |
| `shell-yolo-success.ndjson` | `capture-0b372ecc`, selected tool-owned lines 85–94, result 96, terminal 573 | Successful shell at **yolo**, not native sandbox proof. Command and output replaced with `pwd` and `/fixture/workspace`; native statuses and correlation structure retained. |
| `shell-pending.ndjson` | `capture-2bf46284`, line 30 | Actual final `tool.bash` proposal before a reported approval stall. No evidence establishes whether approval caused the stall; test only proposal/pending visibility. |

The inline rejection test is **synthetic**, based on the recorded reminder-rejection shape (m2r2 capture lines 46–47); a real tool rejection is not available without another model turn. It is not counted as recorded tool-rejection evidence.
