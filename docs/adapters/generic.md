# Declarative harness (`rhand-generic`)

Add a CLI agent with a `[harnesses.<id>]` TOML table; no Rust. Unknown keys are rejected.

| Key | Meaning |
|---|---|
| `bin` (required) | Executable (PATH name or path). Override with `RHAND_<ID>_BIN` (id upper-cased, non-alphanumerics become `_`). |
| `display_name` | Label for `rhand list harnesses`. |
| `args` | Base args. |
| `prompt` | `"stdin"` (default) or `"arg"`. `arg`: replaces `{prompt}` inside any element of `args`; if none, the prompt is appended as the last arg (after model/effort/perms/extra args). `{prompt}` with `prompt="stdin"` is a config error. |
| `model_args` | e.g. `["--model","{model}"]`, appended only when a model is set. Model set without `model_args` -> `unsupported`. |
| `efforts`, `effort_args` | Same pattern with `{effort}`. Effort outside `efforts` (when non-empty) -> `unsupported`. |
| `[perms]` | `read-only`, `workspace-write`, `yolo` -> arg lists. Requested posture missing -> `unsupported`. `native` adds nothing. |
| `persona` | `"unsupported"` (default; persona set -> `unsupported`) or `"prefix"`. |
| `output` | `"text"` (default), `"json"`, `"jsonl"`. |
| `success` | `"exit_code"` (opt-in: exit status 0 is the terminal evidence; reported in a warning and `terminal_evidence()`) or `"json_pointer"` (json/jsonl only: `success_pointer` [+ `success_equals`] must match a stdout line; optional `error_pointer` = true means failed). **Required for `output = "text"`**: `from_spec` rejects a text harness without it. json/jsonl without `success` keep the older rule (exit 0 + text at `text_pointer`). |
| `text_pointer` | JSON pointer to the final text. Required for json/jsonl. jsonl: applied to every line; the last line that has it wins. |
| `session_id_pointer`, `model_pointer` | Optional pointers (json/jsonl). `model_pointer` fills `model.served`. |
| `env` | Env vars set on the child. |
| `billing_sensitive_env` | Ambient env names reported as route conflicts. |
| `version_args` | Args printing the version (for `rhand doctor`). |
| `[mailbox]` | Held-run transport for `--mailbox` (below). Optional. |
| `[home]` | Hosted-mode facts: where this CLI keeps state and login (below). Optional. |

## `[harnesses.<id>.home]`: hosted-mode facts

Used only with `RHAND_HOST` ([EMBEDDING.md](../EMBEDDING.md)). Without a `home` table a hosted run of this harness proceeds but is tagged `rhand_isolation = unverified:no locators declared`: rhand cannot guard what it was not told. With one, it is still `unverified:ancestor instructions not verified for <id>`, never `isolated`. Unknown keys fail loud, in the table and in its sub-tables.

| Key | Meaning |
|---|---|
| `[[home.locators]]` | One entry per place the CLI keeps config, data, sessions or a credential file (below). |
| `auth_env` | Variable names whose non-empty value is an auth path without a stored login. |
| `login_args` | Args of the CLI's native login command, run by `rhand login <id>` (hosted only). `[]` runs the bare binary; omit for no login command (`rhand login <id>` exits 2). |
| `status_args` | Args of a free native status command; exit 0 means logged in. Omit for none (doctor shows `unknown: no status command`). |
| `preflight` | `true`: refuse the run before spawn when no auth path applies. Only set it if you know exactly what counts as a login (the built-in use is codex). Default `false`. |
| `ancestors` | **Not allowed.** A `home` table that declares `ancestors` is rejected at config load (including under a shadowed built-in id): rhand verifies ancestor-instruction behavior per built-in adapter, so a declared harness never claims it. Its hosted runs are always tagged `unverified`. |

A locator:

| Key | Meaning |
|---|---|
| `kind` | `config`, `data`, `sessions` or `auth_file`. |
| `under_home` | Default location relative to `$HOME`. It is also the *personal anchor*: the environment's own path must not equal or sit inside the same path under the account's passwd home. |
| `depth` | Levels below the locator that rhand scans for symlinks into a personal home; `0` = it is a file. |
| `env` | Relocation variables in precedence order, each `{ var = "NAME", under = "sub/path" }` (`under = ""` = the value itself). The first one set in the environment wins. |

Declared locator variables are protected like the built-in ones: they cannot be inherited, and no route or request may set or unset them in a hosted run.

```toml
[harnesses.mycli]
bin = "mycli"
output = "text"
success = "exit_code"

[harnesses.mycli.home]
login_args = ["login"]
status_args = ["status"]

[[harnesses.mycli.home.locators]]
kind = "auth_file"
under_home = ".mycli/auth.json"
depth = 0
env = [{ var = "MYCLI_HOME", under = "auth.json" }]
```

Checked on the built binary with a host whose `HOME` is `/srv/acme/home`: a hosted run of `mycli` (a stand-in `bin = "env"`) succeeded with `rhand_host = /srv/acme/host.toml` and `rhand_isolation = unverified:ancestor instructions not verified for mycli`; `rhand doctor` showed `locator:  auth_file /srv/acme/home/.mycli/auth.json [HOME]` and a `login:` row from the declared `status_args`; a host file whose `inherit` named `MYCLI_HOME` was refused with `MYCLI_HOME (a mycli locator) reaches this environment through inherit; ... Declare it in [env] instead`. Adding `[harnesses.mycli.home.ancestors]` made every command fail at config load with ``home.ancestors` cannot be declared: rhand verifies ancestor-instruction behavior per built-in adapter, so a declared harness always runs hosted as `unverified`.` `rhand list harnesses --template` prints this table, commented.

## `[harnesses.<id>.mailbox]`: held runs (`--mailbox`)

Declares a held transport so `rhand run --mailbox` works for this harness: stdin stays open, rhand writes the prompt and every later message as one JSONL frame, and the child's own stdout lines are the only evidence of consumption and idleness. Without the table, `--mailbox` is refused (exit 2) before any run record exists. Unknown keys fail loud. It needs `output = "jsonl"` and `prompt = "stdin"`.

| Key | Meaning |
|---|---|
| `receipt_pointer` (required) | JSON pointer to the frame id in a stdout line. A line with a string there is the child's receipt: that message is `consumed`. Never inferred from rhand's own writes. |
| `idle_pointer` (required) | JSON pointer that marks an idle line. Must differ from `receipt_pointer`. |
| `idle_equals` | Value the idle pointer must equal. Omitted = present and neither null nor false. |
| `steer` | `true` if the child accepts a frame mid-turn. Default `false`: `--steer` is refused and `queue` is used. Restart is never supported. |

Frame rhand writes (built by a JSON serializer, one line, never templated): `{"id":"<id>","text":"<text>","type":"user"}`. The prompt is the first frame, with id `prompt`; its receipt is consumed internally and not reported as a message receipt.

Idle is proved at a **new boundary only**: an idle line proves idle only if every frame written so far was already consumed (receipt line seen) before it. Any later write, receipt or output invalidates the proof; only a newer idle line proves it again. A run exits `succeeded` only if the last idle proof is current; otherwise it is `failed` / `protocol_error` ("turn was in flight"). `final_text` is the last `text_pointer` value of the turn that proved idle. This is a real integration of a declared transport; it is not evidence of Claude or Codex semantics.

Example, a shell loop that echoes a receipt, a text line and an idle marker per frame (checked against the built binary: `rhand run -H loop --mailbox hi` succeeded with `tags.rhand_mailbox = declared`; a message sent while it ran went `pending` -> `reserved` -> `sent` -> `consumed`, the last cited as `stdout.native:4 declared receipt line`):

```toml
[harnesses.loop]
bin = "sh"
args = ["-c", '''while IFS= read -r line; do id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p'); printf '{"type":"got","id":"%s"}\n' "$id"; printf '{"type":"text","t":"reply to %s"}\n' "$id"; printf '{"type":"idle"}\n'; done''']
output = "jsonl"
text_pointer = "/t"

[harnesses.loop.mailbox]
receipt_pointer = "/id"
idle_pointer = "/type"
idle_equals = "idle"
steer = false
```

## What is and is not claimed

- No live events: the parser buffers stdout and emits nothing per line. The whole answer arrives as `final_text` when the process ends.
- **Persona prefix is a prompt hack**, not a system prompt: the persona text is prepended to the user prompt as `<system>\n...\n</system>\n\n`. The model may treat it as ordinary user text.
- **Text output** (`success = "exit_code"`): exit 0 -> `succeeded`, always with a warning naming the declared opt-in. Empty stdout with exit 0 -> `protocol_error`. Non-zero exit or signal -> `failed` / `harness_crash` with `stderr_tail` in the message.
- **json/jsonl**: exit 0 plus text found at `text_pointer` -> `succeeded` (warning notes there is no native success marker). Unparseable JSON or missing pointer -> `protocol_error`. Unparseable jsonl lines are skipped with a warning unless no line yields text.
- Not supported: `output_schema`, `resume` (both `unsupported`), usage/cost, billing evidence, session reader, streaming. Capabilities report `unsupported` for these and `unverified` (never `supported`) for what the table declares.

## Examples (illustrative, UNVERIFIED against real CLI versions; check each tool's `--help` first)

Start with the [text-mode example](../../examples/harnesses/opencode.toml).
It explicitly accepts exit 0 with usable text. The separate JSON pointer below
is an unverified guess. Check it against a real capture before use.

An `opencode run` style CLI (prompt as argument, JSON-lines output):

```toml
[harnesses.opencode]
display_name = "OpenCode"
bin = "opencode"
args = ["run", "--format", "json"]
prompt = "arg"
model_args = ["--model", "{model}"]
output = "jsonl"
text_pointer = "/part/text"     # guess; verify against real output (see examples/harnesses/ for doc-checked definitions)
version_args = ["--version"]
```

A plain `llm` style CLI (prompt on stdin, text out):

```toml
[harnesses.llm]
display_name = "llm"
bin = "llm"
args = []
prompt = "stdin"
model_args = ["-m", "{model}"]
persona = "prefix"
output = "text"
success = "exit_code"   # required for text output
version_args = ["--version"]
```
