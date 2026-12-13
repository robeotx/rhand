# fixtures/api

Scrubbed for publication; shapes unchanged.

Stdout of the `rhand __api` child (line 1 `rhand_api_meta`, line 2 provider body or `rhand_api_error`).
Real captures via `crates/rhand-api/tests/live.rs` (RHAND_LIVE=1 RHAND_RECORD=1), 2026-10-21, rhand-api 0.1.0, ureq 3.5.0.

| file | provenance |
|---|---|
| deepseek-success.ndjson | REAL. api.deepseek.com, wire openai, requested `deepseek-chat`, served `deepseek-flash`, prompt "Reply with exactly: AGX_OK", max_tokens 16. |
| deepseek-auth-401.ndjson | REAL. Same endpoint with a deliberately invalid key `sk-rhand-invalid-key` (note: DeepSeek echoes the key's last 4 chars masked). |
| openrouter-auth-expired-401.ndjson | REAL. openrouter.ai/api/v1 with the capturing user's OPENROUTER_API_KEY, which OpenRouter reports as expired. |
| openrouter-gpt-6.1-sol-plain.ndjson | REAL (2026-12-02, run capture-193913f0). Plain `openai/gpt-6.1-sol`, no tools in the request: no `tool_calls`, no `annotations`. |
| openrouter-gpt-6.1-sol-online-web-search.ndjson | REAL (2026-12-02, run capture-73ea662a). `openai/gpt-6.1-sol:online` under `--perms read-only`: OpenRouter ran web search server-side (`annotations` of type `url_citation`, 9,430 prompt tokens). rhand 459cb20 recorded it as succeeded; R42 must fail such a reply. Kept as a fixture because R42's pre-launch refusal stops any live request from producing it again. |

Responses carry no secrets (checked: no `sk-` strings). Anthropic shapes are covered by the mock-HTTP tests
in `crates/rhand-api/tests/child_http.rs` (doc-shaped bodies; no ANTHROPIC_API_KEY on this host).
