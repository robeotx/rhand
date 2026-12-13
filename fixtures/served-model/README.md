# Model evidence projections

These are minimal projections of real multi-harness captures from November 12,
2026 (Pacific time). `provenance.json` records each capture label, original SHA-256,
projection and fixture SHA-256. Source runs were read only:

- Codex `capture-73b556c2`, codex-cli 0.167.2: stdout terminal/session
  records and every rollout `turn_context.model`. Other rollout fields and all
  prompt, assistant and tool content are omitted.
- agy `capture-3e14466f`, agy 1.5.7: protocol acknowledgment, session ID,
  model acknowledgment, selected model/effort configuration, terminal and usage.
  Catalogs, messages and tool content are omitted. IDs are retained; the replay
  peer only remaps correlated request IDs, never model values.
- Claude `capture-669ddc65`, Claude Code 2.1.323: last assistant model/identity
  and result status. Assistant content is replaced with an empty array; answer,
  prompt, tool and unrelated result fields are omitted.

The CLI tests use real processes to replay these records, not real provider
calls. Constructed session metadata isolates the Codex reader; it supplies no
model. The runtime unit test appends a constructed later turn to check that the
last native selection wins. Live CLI rows separately check real provider/native
evidence with Luna Low, Flash Low and Haiku Low behind `RHAND_LIVE=1`.
