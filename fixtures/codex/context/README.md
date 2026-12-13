# native context fixture

`usage.jsonl` is the Codex 0.167.0 `thread/tokenUsage/updated` notification
from a local app-server usage probe.
Only thread/turn identities become `parent`/`turn`; numeric usage/window values and
native field names remain unchanged.
The matching native rollout reports the same latest input, cached input, output and window.

The test deliberately replaces cumulative `total` with a much larger synthetic total
to prove independence from `last`; this mutation is not live evidence. Threshold/foreign/
stale/queue orderings are deterministic replays because exact crossing races cannot be
scheduled on demand. The separate ignored live CLI test proves an actual native interrupt.

Fixture inspection: only token numbers, timestamp, protocol method and sanitized IDs;
no prompts, credentials, headers, paths or assistant content.
