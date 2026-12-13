# ACP replay provenance

Sanitized agy 1.5.7 ACP exchanges from November 12, 2026. The recorder
captured both directions of the stdio session. Client labels and working
directories are replaced with public examples. Each JSONL row wraps a
decoded frame in `data`, with `direction` and monotonic `seconds`. No process
is simulated by these files. The tests remap only correlated numeric response
IDs when the client request sequence differs. Tests that alter native frames
or ordering explicitly identify the synthetic case and why it needs one.

`basic` covers two prompt aggregates and selection; `resume-real` covers exact
resume and reselection; `resume-checks` contains the missing-session error;
`default` contains a real permission request; `cancel` contains cancellation
with no reported usage. Credentials were redacted before the source captures
were persisted. No historical `session/load` output is fed into an answer.

`quota-stop.jsonl`: exact `stdout.native` lines 92–93 from a real run (agy, gemini-4-argon-high). The final text chunk is
the quota banner, followed by a correlated `end_turn` with usage. Quota cannot
be triggered on demand, so replay is required. Only the session/RPC correlation
IDs are mapped to the basic handshake during testing; fixture bytes are intact.
The continuation and reset-format variants are explicitly synthetic test inputs.
The excerpt contains only a session UUID, banner, RPC ID and numeric usage; no
credentials, paths, prompts or tool payloads.
