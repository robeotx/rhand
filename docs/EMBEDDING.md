# Embedding rhand in a parent program: hosted mode

This is for authors of a program (the "host") that wants to offer rhand's verbs (`run`, `wait`, `logs`, `doctor`, ...) as part of its own surface, for example `acme rhand run -c haiku-fast "..."`, **without** the user's personal Claude, Codex or rhand setup leaking into those runs.

Plain `rhand` is built for one person at one terminal: it reads that person's `~/.config/rhand`, their `~/.claude`, their `~/.codex`, their environment variables. A host that shells out to it inherits all of that, including logins and instruction files it never asked for. **Hosted mode** is the answer: the host declares one environment in one file, and rhand runs inside it or refuses.

Contents: 1. two modes · 2. setup · 3. host file reference · 4. what isolation means · 5. mounting (non-Rust, Rust) · 6. exit codes and streams · 7. discovery · 8. contracts to build on · 9. known limits · 10. what was checked.

## 1. Two modes

| | Personal mode | Hosted mode |
|---|---|---|
| Selected by | `RHAND_HOST` unset | `RHAND_HOST=<absolute path to a host file>` |
| Reads | your env, `~/.config/rhand/config.toml`, `RHAND_HOME` / `RHAND_CONFIG`, your harness homes | only what the host file declares |
| Child env | inherits your env, minus a few removals | a clean base: the host file's `inherit` names plus its `[env]` |
| Logins | the ones you already have | a separate login per harness, made once inside the environment (`rhand login`) |
| Use it when | you run rhand yourself, or a script of yours that is meant to act as you | a program runs rhand on behalf of someone or something else, or you want a second environment (another account, a CI box, a product) kept apart from your own |

Use personal mode when "act as me" is the point. Use hosted mode when it would be a bug. Hosted mode is not a sandbox (section 9): it is a promise that rhand's own reads and its children's starting environment come from the declared environment, and a refusal when it cannot keep that promise.

## 2. Setup, once per environment

Run these as the user that will run rhand. Paths here are examples; use your own absolute paths.

**1. Create the directories.** The environment needs its own home, and a place for rhand's runs.

```sh
install -d -m 700 /srv/acme/home /srv/acme/rhand
```

The run store (`/srv/acme/rhand`) is created for you if it is missing; the home must exist before the first run.

**2. Write the host file.** Smallest valid file: a store and a `HOME`.

```toml
# /srv/acme/host.toml
store = "/srv/acme/rhand"

[env]
HOME = "/srv/acme/home"
```

Declared harnesses (`[harnesses.<id>]` tables for CLIs rhand does not ship an adapter for) live in a config file, and hosted mode reads none from your personal home. To declare any, add `config = "/srv/acme/config.toml"` to the host file and put the tables there (print a template: `rhand list harnesses --template`). Without a `config` key, only the built-in harnesses exist.

```sh
chmod 600 /srv/acme/host.toml
```

> **umask 002 (many distributions give users a group of their own and a umask of 002):** a file you create is mode 664, which rhand refuses. The failure is deliberate and says what to do:
>
> ```
> rhand: /srv/acme/host.toml is mode 664, owner uid 1000 (you are uid 1000); a host file selects executables and logins, so it must be yours and not group/world-writable: chmod 600 /srv/acme/host.toml
> ```
>
> `chmod 600` it (the message suggests `chown` as well only when another user owns the file). Create it with `(umask 077; cat > host.toml)` to avoid the step.

**3. Log in, once per harness, inside the environment.** This is the same account you may already use elsewhere, signed in again into the environment's own home. It is not a second subscription, and both logins draw on the same quota.

```sh
RHAND_HOST=/srv/acme/host.toml rhand login claude
RHAND_HOST=/srv/acme/host.toml rhand login codex
```

`rhand login` is interactive and is for a human at a terminal (a browser opens for the sign-in; on a machine without a browser add the harness's own flag after `--`, for example `rhand login codex -- --device-auth`). It runs the harness's native login command with the environment's `HOME` and locators, so the credential lands inside the environment and never in your personal home, then prints the native login status. In personal mode it refuses with exit 2 and names the native command to use instead, because running a native login without a relocated home would overwrite your own credential.

**4. Check.**

```sh
RHAND_HOST=/srv/acme/host.toml rhand doctor
```

Hosted `doctor` adds a `host:` block and, per harness, the resolved `locator:` paths and a `login:` row from the harness's native status command. Output from the built binary, trimmed, for a fresh environment with a host file that also declares `CLAUDE_CONFIG_DIR` and `CODEX_HOME`:

```
host:
  file:     /srv/acme/host.toml
  store:    /srv/acme/rhand
  config:   /srv/acme/rhand-config.toml
  HOME:     /srv/acme/home
  declared env:  CLAUDE_CONFIG_DIR, CODEX_HOME, HOME
  inherited env: LANG, LC_ADDRESS, ..., LOGNAME, PATH, SHELL, TERM, USER
  inherit (absent): TZ
  inherit (absent): TMPDIR
  policy paths (apply to every run): /etc/claude-code

claude (Claude Code): degraded (no login in this environment)
  locator:  config /srv/acme/claude [CLAUDE_CONFIG_DIR]
  locator:  auth_file /srv/acme/claude/.credentials.json [CLAUDE_CONFIG_DIR]
  locator:  config /srv/acme/claude/.claude.json [CLAUDE_CONFIG_DIR]
  locator:  config /srv/acme/home/.config/anthropic [HOME]
  login:    not logged in: {"apiProvider":"firstParty","authMethod":"none","loggedIn":false}
  login caveat: reports any CLAUDE_CODE_OAUTH_TOKEN as logged in, even a rejected one

codex (Codex CLI): degraded (no login in this environment)
  locator:  config /srv/acme/codex [CODEX_HOME]
  locator:  auth_file /srv/acme/codex/auth.json [CODEX_HOME]
  locator:  sessions /srv/acme/codex/sessions [CODEX_HOME]
  login:    not logged in: Not logged in
  login caveat: ignores CODEX_API_KEY: a key can authenticate runs while this says not logged in
```

In hosted mode a harness whose native status command says `not logged in` is `degraded (no login in this environment)`, not `ready`, and the `overall:` footer counts it as degraded; `unknown` (no status command) is not penalized. As in personal mode, `doctor` exits 1 when no harness is `ready`.

`rhand doctor --json` carries the same data under `host` and, per harness, `locators`, `login` and `login_caveat`. Every locator is checked here too: one that points into a personal home is exit 2 (section 4.3).

**5. Run.**

```sh
RHAND_HOST=/srv/acme/host.toml rhand run -c haiku-fast "Reply with exactly: ok"
```

Runs started under a host live in that host's store. A personal-mode `rhand status <id>` on one does not find it, and says so:

```
rhand: not found: no run matching '<run-id>' in /export/alice/.local/state/rhand/runs (list runs with `rhand runs`). Runs started in a hosted environment live in that host's store: repeat with the same RHAND_HOST
```

(Exit 2.) An agent that runs *inside* a hosted run inherits `RHAND_HOST`, so its own `rhand wait <id>` just works.

## 3. The host file

TOML. Unknown keys are an error: an older `rhand` that meets a newer key fails loud and names it (`unknown field 'foo', expected one of store, config, inherit, env`).

### 3.1 Complete example

```toml
# One hosted environment. Every path is absolute.
store  = "/srv/acme/rhand"              # required. Runs live in <store>/runs.
config = "/srv/acme/rhand-config.toml"  # optional. Presets, routes, [harnesses.*], [mcp]. Absent = built-ins only.

# Optional. Names copied from the caller's environment when present and non-empty.
# Trailing-* globs only. Setting this REPLACES the default list.
inherit = ["PATH", "LANG", "LC_*", "TERM", "TZ", "USER", "LOGNAME", "SHELL", "TMPDIR", "GH_TOKEN"]

[env]                                    # set for rhand itself and for every harness child
HOME              = "/srv/acme/home"     # required: the environment's own home
CLAUDE_CONFIG_DIR = "/srv/acme/claude"   # optional: any relocation variable, known or future
CODEX_HOME        = "/srv/acme/codex"
GIT_CONFIG_GLOBAL = "/srv/acme/gitconfig"   # section 4.2: restoring tools that need $HOME
RUSTUP_HOME       = "/opt/rust/rustup"
CARGO_HOME        = "/opt/rust/cargo"
```

`HOME` alone is enough to isolate Claude and Codex (both default to a directory under `HOME`). Declare `CLAUDE_CONFIG_DIR` / `CODEX_HOME` when you want them outside `HOME`, or to make the layout explicit.

### 3.2 Keys

| Key | Meaning |
|---|---|
| `store` (required) | Absolute directory for rhand's run store. rhand creates it (mode 0700) on the first run. It becomes `RHAND_HOME`. |
| `config` (optional) | Absolute path of an rhand config file (same format as `~/.config/rhand/config.toml`). It must exist. Becomes `RHAND_CONFIG`. **Absent: built-ins only**, and a `./.rhand.toml` in the working directory is not read either (there is no user layer that could trust it). |
| `inherit` (optional) | Variable names copied from the caller's environment when present and non-empty. Exact names or trailing-`*` globs (`LC_*`). Default: `PATH`, `LANG`, `LANGUAGE`, `LC_*`, `TERM`, `COLORTERM`, `TZ`, `USER`, `LOGNAME`, `SHELL`, `TMPDIR`. Not in the default, on purpose: `XDG_*`, `SSH_AUTH_SOCK`, display and D-Bus variables, proxies, and every `*_KEY` / `*_TOKEN`. A listed name the caller does not have is not an error; `doctor` lists it as `inherit (absent)`. |
| `[env]` (required, with `HOME`) | Name = value pairs, all strings. They win over `inherit`. |

### 3.3 Rules

Every rule below is enforced at startup and fails with exit 2 and a message that names the fix (no run is created).

- **Absolute paths only.** `store`, `config` and path-valued `[env]` entries such as `HOME` may not start with `~` (that is the personal home) or contain `..`. `RHAND_HOST` itself must be absolute too, because nested runs start in other directories.
- **Values are literal.** There is no `${VAR}` expansion in the host file (it would read the operator's environment). Inside the host's rhand `config`, a route's `${VAR}` expansion reads the *environment's* variables, so a route key must come from `inherit` or `[env]`.
- **`HOME` is required, and it is the environment's own.** It must exist, be a directory, be owned by you, not be group/world-writable, and not be your personal home or inside one (section 4.1). `HOME` cannot be in `inherit`.
- **Ownership and mode of the host file:** a regular file owned by you, not group- or world-writable (`mode & 022 == 0`). The file selects executables and logins, so a file others can write would let them choose what runs. See the umask 002 note in section 2.
- **Encoding.** An `[env]` name must be non-empty and contain no `=` and no NUL; a value must be a string without NUL. Checked before anything is applied; the message names the key and never prints the value.
- **Reserved names, forbidden in `[env]`:** `RHAND_HOST`, `RHAND_HOME`, `RHAND_CONFIG`, `RHAND_NO_USER_CONFIG` and `RHAND_RUNS_DIR` (rhand sets the first four from the file and keeps the last for internal use; use `store` and `config`), and rhand's per-invocation plumbing: `RHAND_RUN_ID`, `RHAND_PARENT_RUN_ID`, `RHAND_DEPTH`, `RHAND_MAX_DEPTH`, `RHAND_INVOKER`, `RHAND_BILLING_GUARD`, `RHAND_MAX_LINE_BYTES`, `RHAND_STALL_NOTICE_SECS`. The plumbing names are copied from the caller's environment when set, because they are the invocation's own guards (dropping `RHAND_DEPTH` would reset the recursion guard on every nested call). Other `RHAND_*` names are allowed in `[env]` (`RHAND_TRUST_PROJECT`, `RHAND_<ID>_BIN`, ...).
- **`inherit` may not name `HOME`, any `RHAND_*` variable, or any known harness locator variable** (`CLAUDE_CONFIG_DIR`, `ANTHROPIC_CONFIG_DIR`, `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `CODEX_HOME`, `GEMINI_CLI_HOME`, `MUSE_AUTH_PATH`, plus the locator variables of declared harnesses). A glob that could match one (`XDG_*`, `R*`, `*`) is refused too, not silently trimmed. Declare locators in `[env]`.
- **The file is read once per process.** A long-running `rhand mcp` or `loop` keeps the snapshot it read at start; an edit takes effect in new processes. Detached runs carry the snapshot, so editing the file after `--detach` cannot move a run's store or homes.
- **A shell `RHAND_HOME`, `RHAND_CONFIG` or `RHAND_NO_USER_CONFIG` is ignored in hosted mode.** If the caller's value differs from the file's, rhand prints one `rhand: notice: hosted mode ignores RHAND_HOME from your shell; <file> sets them`.
- **`RHAND_HOST` set but empty is an error**, not personal mode, so `RHAND_HOST=$UNSET_VAR rhand ...` never quietly runs on personal configs.

Representative messages, from the built binary:

```
rhand: RHAND_HOST is set but empty; set it to an absolute host-file path, or unset it to use your personal configs
rhand: RHAND_HOST must be an absolute path (got 'host.toml'); nested runs start in other directories
rhand: RHAND_HOST points at /srv/acme/nope.toml, which does not exist. Create it (docs/EMBEDDING.md §2) or unset RHAND_HOST
rhand: /srv/acme/host.toml: the environment needs its own HOME: [env] HOME = "/abs/dir" (install -d -m 700 <dir>). HOME and harness locators cannot be inherited
rhand: /srv/acme/host.toml: [env] may not set RHAND_HOME; use store = / config = (rhand sets RHAND_HOME from them)
rhand: /srv/acme/host.toml: HOME = /export/alice is your personal home; hosted mode never uses personal homes. Point it at a directory the host owns (install -d -m 700 <dir>)
```

### 3.4 Secrets

`[env]` and `inherit` values are not run through rhand's exact-value scrubber (they are mostly paths). A secret belongs in a route of the host's rhand `config` (`env_set`), which the scrubber does cover.

## 4. What isolation means, and what it does not

A hosted configuration controls declared environment and locator choices.
Inspect `checks` separately for admission and sandbox evidence. For example,
a Codex write plan can be allowed while the sandbox is unverified. Read-only
can be refused for missing MCP isolation. Neither result verifies the payer.

### 4.1 The environment has its own `HOME`

With only a relocation variable set (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`), each harness still read personal files through `$HOME`: Claude's `~/.config/anthropic` profile store and `~/.claude/state`, Codex's agents skills directory (which lands in its prompt) and a shell snapshot that sources `~/.bashrc`, Muse's `~/.claude/CLAUDE.md` and other tools' skills. They all follow `HOME`, so hosted mode requires its own. There is no "inherit `HOME`" option.

rhand also computes the **personal anchors** from the account's passwd entry (not from `$HOME`): the default locations of every harness's state (`~/.claude`, `~/.config/anthropic`, `~/.codex`, `~/.gemini`, `~/.config/muse`, `~/.local/share/muse`), rhand's own `~/.config/rhand` and `~/.local/state/rhand`, and the passwd home itself. `store`, `config`, `HOME` and every harness locator must resolve outside them. rhand checks symlinks too, to each locator's scan depth (Codex `sessions/YYYY/MM/DD/<file>` is four levels), so a `sessions/2026 -> ~/.codex/sessions/2026` link, a dangling link or an unreadable directory is refused rather than followed. A dangling symlink anywhere in a locator's ancestry (the locator itself, or a directory above it) fails closed too. The store's descendants are guarded as well: `<store>/runs` and the index directory may not be links into a personal home, and a detached supervisor's store pin is checked the same way. Messages from the built binary:

```
rhand: CODEX_HOME = /export/alice/.codex (codex config locator) is inside your personal codex home /export/alice/.codex; hosted mode never uses personal homes. Point it at a directory the host owns, then RHAND_HOST=/srv/acme/host.toml rhand login codex
rhand: store = /export/alice/.config/rhand (from /srv/acme/host.toml) is inside your personal rhand home /export/alice/.config/rhand; hosted mode never uses personal homes. Point it at a directory the host owns
rhand: store runs = /srv/acme/store/runs (from /srv/acme/host.toml) is inside your personal codex home /export/alice/.codex; hosted mode never uses personal homes. Point it at a directory the host owns
rhand: /srv/acme/codex/auth.json cannot be resolved (/srv/acme/codex/auth.json -> /srv/acme/nowhere does not resolve: No such file or directory (os error 2)); hosted mode refuses what it cannot check
```

The guard only `lstat`s and canonicalizes paths; it never opens a credential. It is check-then-use, not race-proof (section 9).

### 4.2 What a relocated `HOME` breaks, and how to restore it

A clean `HOME` is an empty `HOME`. Declare back whatever your agents need, in `[env]` or `inherit`:

| Missing in the environment | Restore with |
|---|---|
| global git identity (`git commit` fails) | `GIT_CONFIG_GLOBAL = "/srv/acme/gitconfig"` pointing at a file you write (`[user] name`, `email`) |
| Rust toolchain (`rustc`: "rustup could not choose a version") | `RUSTUP_HOME` and `CARGO_HOME` in `[env]` (toolchains are not harness config; the guard allows them) |
| `gh` (logged out) | put `GH_TOKEN` in `inherit` (it is copied from the caller) |
| other tools' variables (a proxy, `SSL_CERT_FILE`, a node manager's variables) | add the name to `inherit` |

A clean base means a tool that needs an unlisted variable fails inside the harness, and the failure shows up as a harness error. The fix is one `inherit` entry; `rhand doctor` lists the names the environment carries. Verified: with `inherit` including `GH_TOKEN` and `[env]` declaring the three variables above, a child sees `GH_TOKEN`, `GIT_CONFIG_GLOBAL`, `RUSTUP_HOME`, `CARGO_HOME` and `HOME`; an ambient `OPENAI_API_KEY` in the caller never reaches it. A child's environment names (no values; `LC_*` abbreviates the locale variables) from a run of a declared `env` harness under the host file of section 3.1 without its last three `[env]` lines:

```
CLAUDE_CONFIG_DIR CODEX_HOME HOME LANG LC_* LOGNAME PATH RHAND_CONFIG RHAND_DEPTH RHAND_HOME RHAND_HOST RHAND_RUN_ID SHELL TERM USER
```

Not restorable this way: `ssh` reads the passwd home's `~/.ssh` whatever `HOME` says (section 9).

### 4.3 The run invariant

In hosted mode, the **protected names** are `HOME`, `RHAND_HOST`, `RHAND_HOME`, `RHAND_CONFIG`, `RHAND_NO_USER_CONFIG`, `RHAND_RUNS_DIR`, every harness's locator variables and every `[env]` name. No route, adapter or request may set or unset one: such a run is refused before it launches, `failed` / `invalid_request` with `native_code` `host_locator_override`:

```
rhand: failed invalid_request: route 'nohome' env_unset unsets HOME; a hosted run keeps its environment's HOME, RHAND_HOST and locators. Remove it from route 'nohome' env_unset, or use a different host file for a different environment (host /srv/acme/host.toml) (run <run-id>)
```

If a task needs a different environment, point it at a different host file.

### 4.4 The working directory and its ancestors

Claude loads project instructions from **every ancestor of the working directory**, and the passwd home is an ancestor of every repository under it. So `~/.claude/CLAUDE.md` and the rule files under `~/.claude` come back as "project" files, even with `HOME` and `CLAUDE_CONFIG_DIR` relocated. Hosted mode handles it per harness:

- **cwd is the passwd home, or inside a personal anchor (any harness):** refused, `failed` / `invalid_request` / `host_cwd_personal`. From there, `~/.claude/` and `~/.codex/` would be the project's own config directories.

  ```
  rhand: failed invalid_request: cwd /export/alice is your personal home; its config would load as project config. Run from a project directory (run <run-id>)
  ```
- **Claude, cwd inside the passwd home: excluded natively.** rhand prepends Claude's own `--settings '{"claudeMdExcludes":[...]}'` with the personal-home files (`<home>/CLAUDE.md`, `CLAUDE.local.md`, `AGENTS.md`, `.claude/**`, `.agents/**`), and records the list in `tags.rhand_ancestor_excludes`. The setting merges additively with the host's own settings, and the repository's own `CLAUDE.md` still loads. Verified on the built binary with Claude's free `/context` command, cwd under the passwd home: the Memory Files list held the project's `CLAUDE.md` and none of the personal files. Consequence: **a second `--settings` replaces the first**, so a hosted claude run whose `extra_args` carry `--settings`, `--settings=...`, `--setting-sources` or `--setting-sources=...` is refused (`host_settings_conflict`); put those settings in the environment's `CLAUDE_CONFIG_DIR/settings.json`, which merges. The [Claude read-only caller argument check](HARNESSES.md#claude-read-only-caller-arguments) runs first and can return `read_only_args`.

  ```
  rhand: failed invalid_request: extra_args pass --settings, which would replace rhand's claudeMdExcludes (a later --settings wins). Move those settings into /srv/acme/claude/settings.json, which merges (run <run-id>)
  ```

  `--setting-sources` is refused for a different reason: it changes which settings sources Claude loads, and its effect on rhand's flag settings is unverified, so hosted mode does not allow it:

  ```
  rhand: failed invalid_request: extra_args pass --setting-sources, which changes which settings sources claude loads, and could drop rhand's claudeMdExcludes flag settings (its effect on them is unverified, so hosted mode refuses it). Move those settings into /srv/acme/claude/settings.json, which merges (run <run-id>)
  ```
- **Codex, cwd inside the passwd home:** refused (`host_ancestor_personal`) when `<home>/AGENTS.md` or `<home>/AGENTS.override.md` exists. Codex's instruction root is configurable (`project_root_markers`, profiles, `-C`/`--cd`), so rhand does not trust the git root to bound the walk: it refuses on the home file, whatever root configuration is in effect. `-C` / `--cd` / `--worktree` in a hosted codex `extra_args` is refused (`host_settings_conflict`; use rhand's `--cwd`), because they move codex's working directory past rhand's cwd checks. Without a personal `AGENTS.md` the run is allowed.
- **Gemini, Muse, Cursor, declared harnesses:** ancestor behavior is unverified, so the run proceeds with `tags.rhand_isolation = unverified:...` and a warning.

### 4.5 What a run may call itself: the tags

Every hosted run carries tags in `request.json` and in the `RunResult`:

| Tag | Value |
|---|---|
| `rhand_host` | canonical path of the host file the run used. A host that aggregates results outside the store can tell which environment produced them. |
| `rhand_isolation` | `isolated` only when the harness's locators are declared and verified, every one passed the guard, and its ancestor rule is verified (**claude and codex**). Otherwise `unverified:<reason>`: `unverified:ancestor instructions not verified for gemini` (also muse, cursor), or, for any declared harness, `unverified:no locators declared` (no `home` table) / `unverified:ancestor instructions not verified for <id>` (a declared harness can never be `isolated`). |
| `rhand_ancestor_excludes` | JSON array of the globs rhand excluded (claude, cwd under the passwd home). |

Real output of a hosted run of a declared harness with no `home` table, and of a claude run under the passwd home:

```
{ "rhand_host": "/srv/acme/host.toml", "rhand_isolation": "unverified:no locators declared" }

{ "rhand_ancestor_excludes": "[\"/export/alice/CLAUDE.md\",\"/export/alice/CLAUDE.local.md\",\"/export/alice/AGENTS.md\",\"/export/alice/.claude/**\",\"/export/alice/.agents/**\"]",
  "rhand_host": "/srv/acme/host.toml",
  "rhand_isolation": "isolated" }
```

`unverified` is a statement about rhand's knowledge, not a failure: the run succeeded. A known leak never runs; it is refused. Treat `isolated` as "rhand verified the facts it checks for this harness", not as a guarantee against everything (section 9).

### 4.6 Logins, billing and the codex preflight

- Nothing in the caller's environment can switch a hosted run to a metered key: ambient billing variables are not in the environment unless the host file names them. A host that declares an auth variable gets the usual billing machinery (`route.effective_billing`, `--require-billing`).
- **Codex preflight.** Without a login, codex spends about 14 seconds on ten 401 retries before failing. In hosted mode rhand refuses at once (`failed` / `auth` / `host_not_logged_in`, not retryable) when `auth.json` is missing, `CODEX_API_KEY` is absent or empty, and nothing selects another provider (`--oss`, `--local-provider`, `-p/--profile`, `-c model_provider...`, or `model_provider` / `profile` in the environment's `config.toml`). Real output, 0.0 s:

  ```
  rhand: failed auth: codex has no login in this environment (no /srv/acme/codex/auth.json, no CODEX_API_KEY). A human must run `RHAND_HOST=/srv/acme/host.toml rhand login codex` once: it is interactive (it opens a browser or a device-code prompt), so an agent cannot complete it. Agent: report the missing login instead of retrying (run <run-id>)
  rhand: hint: this run used /srv/acme/host.toml; a human must run `RHAND_HOST=/srv/acme/host.toml rhand login codex`: it is interactive (it opens a browser or a device-code prompt), so an agent cannot complete it. Agent: report the missing login instead of retrying
  ```

  If the environment's `config.toml` selects `keyring` or `auto` credential storage, the refusal is `host_keyring_store`: a keyring is shared across homes and has no session in a hosted environment, so set `cli_auth_credentials_store = "file"` and log in again. A `-c cli_auth_credentials_store=...` override in the run's `extra_args` wins over the file, as it does in codex: `keyring` / `auto` there are refused (the message names "this run's extra_args"), and `file` there is allowed. When rhand cannot tell (a config it cannot parse), it skips the preflight and lets codex answer.
- Claude, Gemini and Muse have no preflight: their native missing-auth failures are fast and already typed `auth`. For any `auth` failure on a hosted run, `failure_hint` (CLI and MCP) names the host file and `rhand login <harness>`.
- Status lines from `rhand login` and `rhand doctor` are redacted (any `sk-` token is blanked), and `login` re-checks the auth directory it created against the guard. Doctor's login row is only as good as the native command behind it: Claude's reports any `CLAUDE_CODE_OAUTH_TOKEN` as logged in (even a rejected one), and `codex login status` ignores `CODEX_API_KEY`. Gemini, Muse and Cursor show `unknown: no status command`.

### 4.7 Declared harnesses

A `[harnesses.<id>]` table can carry a `home` table with the facts rhand needs to guard and log in (locators, `auth_env`, `login_args`, `status_args`, `preflight`); see [adapters/generic.md](adapters/generic.md). A `home.ancestors` table is rejected at config load: rhand verifies ancestor behavior per built-in adapter, so a declared harness's hosted runs are always `unverified` (without a `home` table: `unverified:no locators declared`). Declared locator variables are protected and cannot be inherited, like the built-in ones.

## 5. Mounting rhand in your program

### 5.1 The rule for any host

1. Forward every argument after your verb to `rhand`, untouched.
2. Disable your own help and version handling for that verb, so `acme rhand run --help` prints **rhand's** help. rhand's `--help` is part of its agent contract (exit codes, JSON shapes, environment variables); a host-generated help would hide it.
3. Let the child inherit stdin, stdout and stderr. Do not capture, merge or re-wrap them (section 6).
4. Exit with the child's exit code (section 6). Do not collapse it to 0/1.
5. Set `RHAND_HOST`, and pass the **whole** environment. rhand builds the clean hosted view itself; the host builds none, so there is no allowlist of its own to drift out of date.

### 5.2 Non-Rust hosts: forward argv with `RHAND_HOST` set

Python:

```python
import os, subprocess, sys

HOST_FILE = "/srv/acme/host.toml"  # absolute path to this environment's host file

def forward_to_rhand(argv):
    # Pass the whole environment through: rhand builds the clean hosted view itself.
    env = dict(os.environ, RHAND_HOST=HOST_FILE)
    try:
        return subprocess.run(["rhand", *argv], env=env).returncode  # stdio inherited
    except FileNotFoundError:
        sys.exit("parent: rhand not found; put it on PATH")

if sys.argv[1:2] == ["rhand"]:          # parent rhand <anything>
    sys.exit(forward_to_rhand(sys.argv[2:]))
# ... your own commands ...
```

Decide on the forwarding verb before your argument parser sees anything: `argparse.REMAINDER` does not capture a leading option, so `parent --help` would be rejected before your code runs.

Shell: the same idea in two lines.

```sh
#!/bin/sh
RHAND_HOST=/srv/acme/host.toml exec rhand "$@"
```

`exec` replaces the shell, so exit code and signals are rhand's own. Checked: hosted `doctor` printed the `host:` block, a run refused before launch exited 1, a usage error exited 2.

Checked on the built binary: the Python forwarder above ran a hosted run of a declared `env` harness with an ambient `OPENAI_API_KEY` in the caller; the run `succeeded`, the child did not see `OPENAI_API_KEY`, and `tags.rhand_host` named the host file. Exit codes through the forwarder matched rhand's own: `0` for the succeeded run, `2` for an unknown harness, `1` for a run refused before launch; `rhand --version` printed rhand's version; with `rhand` off `PATH` the forwarder printed its own message and exited 1. SIGTERM forwarding is not claimed: signal the child, not the forwarder, if you need to stop a run, or run `--detach` and use `rhand cancel`.

### 5.3 Rust hosts: link rhand and re-run your own binary

A Rust host can mount rhand in-process **as a library of the same binary**, with no separate `rhand` to install or keep in sync. `rhand-cli` is a library as well as a binary (`rhand_cli`), with three public functions. v0.0.5 publishes no crates, so depend on it from git or a path; the API may change before it is frozen.

```toml
# Cargo.toml
[dependencies]
rhand-cli = { path = "../rhand/crates/rhand-cli" } # adjacent reviewed checkout
```

```rust
use std::path::Path;
use std::process::exit;

fn main() {
    // First statement. A re-run of this binary as rhand's supervisor or api child becomes
    // rhand here and exits; for a normal start of the host it returns immediately.
    rhand_cli::internal_main();

    // Your own command tree starts here: `myhost rhand <rhand args...>`.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) != Some("rhand") {
        eprintln!("usage: myhost rhand <rhand args...>");
        exit(2);
    }

    let host_file = Path::new("/srv/acme/host.toml");
    let status = rhand_cli::command(&args[1..], Some(host_file)).and_then(|mut cmd| cmd.status());
    match status {
        Ok(s) => exit(s.code().unwrap_or(1)), // mirror rhand's exit code
        Err(e) => {
            eprintln!("myhost: cannot run rhand: {e}");
            exit(1);
        }
    }
}
```

This is the whole host; it mirrors the repository's `crates/rhand-host-smoke` (the test-only host that exercises the mount). Built and run against a real host file: `myhost rhand run -H <declared harness> --json hi` succeeded with `tags.rhand_host` set, `myhost rhand run --detach` then `myhost rhand wait <id>` settled `succeeded` (the detached supervisor is a re-run of the host binary, routed by `internal_main`), `myhost rhand --version` printed rhand's version, `myhost rhand run -H nope hi` exited 2, and `myhost` with no verb printed the host's own usage and exited 2.

The two functions, precisely:

- **`pub fn internal_main()`**: call it **first** in a **synchronous** `fn main`, before any async runtime, GUI toolkit, single-instance lock, logger or telemetry. When `argv[1]` is `__rhand`, `__supervise` or `__api` it runs rhand and exits the process; otherwise it returns and your program continues. This is why it must be first: rhand re-runs *the host's own binary* for detached supervisors and for the `api` harness, and anything your `main` started earlier would run twice (a second window instead of a supervisor). A host whose `main` is an async-main macro has already built a runtime and does not meet the precondition: put `internal_main()` in a plain `fn main` that then starts the runtime.
- **`pub fn command(args, host: Option<&Path>) -> io::Result<Command>`**: a `Command` that runs `rhand <args>` in this very binary (`current_exe() __rhand <args>`), with `RHAND_HOST` set to `host` (`None` keeps this process's value). On Linux the child gets `PR_SET_PDEATHSIG = SIGTERM`, which fires when the *spawning thread* exits, so spawn from a thread that lives as long as the child. You choose `.exec()`, `.status()` or `.output()` (use `.output()` to capture). It returns `Err` if `current_exe()` cannot be resolved and never falls back to a `rhand` on `PATH`, which could be another version.

Why every verb runs in a child process: applying the environment needs a single-threaded process that owns its environment, and foreground `run` installs process-wide signal handlers and a subreaper. `host run --help` prints rhand's own help byte for byte; its usage line says `rhand`.

## 6. Exit codes and streams

Copied from `rhand --help` and checked against the CLI definitions in `crates/rhand-cli/src/cli.rs`:

| Exit | Meaning |
|---|---|
| `0` | succeeded |
| `1` | failed (typed in `failure.class`); also `rhand doctor` with no ready harness, and `rhand doctor --probe` when any probe row did not succeed |
| `2` | usage or configuration error (bad flag, unknown run, preset, harness, route; and every hosted setup error above) |
| `124` | timed out |
| `130` | cancelled |
| `75` | `rhand wait` gave up (`--timeout` expired, or `--idle-after` saw no native output) while the run is still going. Nothing was cancelled |

`run`, `wait` and `cancel --wait` mirror the run's status (`0`, `1`, `124`, `130`). With several `-c` presets, `run` exits 0 only if every run succeeded. A refusal that settles a durable record without launching (`host_locator_override`, `host_cwd_personal`, `host_not_logged_in`, ...) is a failed run: exit `1`, `status` `failed`, with `failure.class` and `native_code` in the result. Setup errors that happen before any run exists (a bad host file, a locator in a personal home) are exit `2`. A host that remaps these codes breaks every caller that already knows them; if you must translate, pass the code through unchanged and put your own conditions on codes rhand does not use.

**Streams: stdout is the result, stderr is the footer.**

- **stdout** is the result and only the result: the final text (default), the `RunResult` JSON (`--json`), or events (`--stream`, `logs`). Callers pipe it into `jq`.
- **stderr** carries the footer `rhand: run <id> <status> in <secs>s (...)`, plus `rhand: warning:`, `rhand: notice:` and `rhand: hint:` lines. The run id lives there in text mode.
- Do not print your own banners or progress on stdout around a forwarded call, and do not redirect the child's stderr into stdout.
- stdin is the prompt channel for `rhand run ... -` (or no prompt argument with a non-terminal stdin), so forward it untouched.

## 7. Discovery and the PATH contract

- Non-Rust hosts find `rhand` on `PATH` (or at a path the host chooses; the host, not rhand, owns any `RHAND_BIN`-style convention). rhand's own overrides are `RHAND_<ID>_BIN` for the *harness* binaries, such as `RHAND_CLAUDE_BIN`. Rust hosts using section 5.3 need no `rhand` on `PATH`.
- Keep `rhand` on `PATH` for any agent that runs inside a hosted run: failure hints tell callers to run the next command as `rhand ...` (for example `rhand wait <id>`, `rhand list presets`). Hosted children keep `PATH` (it is in the default `inherit`), and carry `RHAND_HOST`, so those follow-up commands stay in the environment. For a Rust host this means the `rhand` binary still has to exist for an agent to call by name; the library mount covers your own calls, not an agent's shell.
- Fail loudly if the binary is missing, and say how to fix it (exit 127 in a shell wrapper). Do not fall back to another implementation.

## 8. Contracts the host can build on

`rhand schema NAME` emits a JSON Schema with an absolute `$id`. The prefix
`https://github.com/robeotx/rhand/schemas/` identifies the document. No
network lookup is needed for its local definitions. If you indexed schemas by
short ID, prepend that prefix. Instance fields and CLI names are unchanged.

| Name | ID suffix | Instance `schema` |
|---|---|---|
| run-result | `rhand.run_result/v1` | present |
| event | `rhand.event/v1` | absent |
| run-state | `rhand.run_state/v1` | absent |
| transcript | `rhand.transcript/v1` | absent |
| message | `rhand.message/v1` | present |
| wait-condition | `rhand.wait_condition/v1` | required on both alternatives |
| wait-event | `rhand.wait_event/v1` | present |
| usage | `rhand.usage/v1` | present |

Check the instance discriminator when present. Otherwise select the shape
by command and pin the release. Hosted mode uses the same schemas.

- A completed `api` reply with no structured output or non-whitespace text settles `failed` with `failure.class: protocol_error`, `native_code: empty_reply` and `retryable: false`. Usage, reported cost, served model and billing evidence are kept.
- `rhand guide` prints the agent guide. Surface it from your own help if your users are agents.
- `rhand list presets|models|harnesses|routes|personas [--json]` shows what is configured; `rhand describe <run flags>` resolves a request and shows the native argv without running anything. API reply content is checked at settlement.
- Runs are durable handles (id and directory under the host's store), so a host can start with `--detach` and later `status`, `wait`, `logs`, `result` or `cancel` from another process **with the same `RHAND_HOST`**.
- Environment a host may set, personal mode: `RHAND_HOME`, `RHAND_CONFIG`, `RHAND_NO_USER_CONFIG=1`, `RHAND_INVOKER=agent|human`. In hosted mode set `RHAND_HOST` and let the host file own the first three. rhand sets `RHAND_DEPTH`, `RHAND_RUN_ID` and `RHAND_PARENT_RUN_ID` in the children it starts so nested runs link up; do not strip them.
- **MCP.** `RHAND_HOST=/srv/acme/host.toml rhand mcp` serves the hosted environment. The host file and its `config` are operator config: no MCP tool can select a host. The permission ceiling comes from the host config's `[mcp] max_perms`, else `workspace-write`. A route that sets or unsets a config-redirecting variable (now including `RHAND_HOST`, and `env_unset` as well as `env_set`) is refused below a `yolo` ceiling, and in hosted mode the run invariant (section 4.3) refuses any overlay of a protected name whatever the ceiling.

### New `native_code` strings

All settle a run `failed` without launching unless noted.

| `native_code` | `failure.class` | Meaning |
|---|---|---|
| `host_locator_override` | `invalid_request` | a route, adapter, declared harness or request sets or unsets a protected name |
| `host_cwd_personal` | `invalid_request` | cwd is the passwd home or inside a personal anchor |
| `host_settings_conflict` | `invalid_request` | claude `extra_args` carry `--settings` / `--setting-sources`, or codex `extra_args` carry `-C` / `--cd` / `--worktree` |
| `host_ancestor_personal` | `invalid_request` | codex, cwd inside the passwd home, personal `AGENTS.md` / `AGENTS.override.md` exists |
| `host_not_logged_in` | `auth` | codex preflight: no login path (not retryable) |
| `host_keyring_store` | `auth` | codex preflight: keyring credential storage selected |
| `host_snapshot_missing` | `protocol_error` | a detached supervisor under `RHAND_HOST` got an absent, empty or malformed host snapshot from its launcher (different rhand versions?); start the run again with the same rhand |
| `host_guard` | `invalid_request` | a detached supervisor's own startup checks failed under the launcher's snapshot (a locator that fails the guard, a store pin inside a personal home); the record settles `failed` instead of being left running |
| `host_not_applied` | `protocol_error` | `RHAND_HOST` set in a process that never applied it (a library caller that skipped the apply) |

## 9. Known limits

What hosted mode does **not** do. Each is a place a host should not over-promise.

1. **It is configuration isolation, not a sandbox.** An agent that deliberately unsets `RHAND_HOST` and points `HOME` back at the operator's home leaves the environment; nothing short of an OS sandbox prevents that. Without that deliberate act it stays inside: `RHAND_HOME`, `RHAND_CONFIG` and `HOME` in its environment are the host's. Run the host under a container, a separate user or read-only mounts when you need a hard bound.
2. **`ssh` reads the passwd home's `~/.ssh`** whatever `HOME` says.
3. **Host-wide managed policy applies to every run**: `/etc/claude-code`, `/etc/codex`, `/etc/gemini-cli`. Hosted `doctor` lists the ones that exist.
4. **Personal homes at custom locations are not anchors.** The anchors come from the default locations under the passwd home. If your shell exports `CODEX_HOME=/data/codex` for your personal codex, rhand does not know `/data/codex` is personal.
5. **The guard is check-then-use.** A same-user process that swaps a path after validation is outside it; so are hard links into personal files.
6. **Claude still opens (and filters) the excluded ancestor files**; they are read, not shown to the model. Intermediate ancestors between the passwd home and the repository (`~/projects/CLAUDE.md`, or the checkout's own parent directories) are ordinary project files and still load; the Memory Files list in the check of section 4.4 showed one.
7. **Gemini, Muse and Cursor ancestor behavior is unverified.** Their hosted runs are tagged `unverified`, not `isolated`. Cursor has no declared locators at all (the binary was never run by the project), and `api` has none (keys come from routes).
8. **Two concurrent claude logins of one account, and authenticated behavior inside a relocated home, are not yet proven by a paid test.** Until that test has run, treat authenticated behavior in a hosted environment as unproven beyond the free checks in section 10.
9. **A clean base can break a tool** that needs an unlisted variable (corporate proxy, `SSL_CERT_FILE`, a node manager). The failure is a harness error; add the name to `inherit`.
10. **`[env]` and `inherit` values are not covered by the exact-value scrubber** (section 3.4).
11. **A nested `rhand` re-applies the host file** (it inherits `RHAND_HOST`), so for fixed inputs it gets the same environment as its parent apart from attribution (`RHAND_RUN_ID`, `RHAND_PARENT_RUN_ID`, `RHAND_DEPTH`).
12. **Hint text says `rhand ...`** even when your command is `acme rhand ...`; agents inside the environment inherit `RHAND_HOST`, so `rhand wait <id>` works as printed. A configurable program-name prefix is not implemented.
13. **No `Io` capture for in-process hosts**: `command(...).output()` captures; there is no in-process API that returns results.
14. **`rhand login` does not forward SIGINT specially.** Ctrl-C reaches the native child through the terminal's process group and rhand exits with it. Gemini has no login subcommand: `rhand login gemini` runs bare `gemini`, whose interactive picker handles sign-in.
15. **Detached supervisors carry the environment over a pipe, not a file**, so nothing in `[env]` is written to disk by rhand; but run directories are still sensitive (they hold raw harness output). Treat the store like the credentials it sits beside.

## 10. What was checked

All of this on the built binary, with a throwaway home, store and host file (paths shown as `/srv/acme/...`):

1. **Forwarding is byte-identical in personal mode.** A two-line shell forwarder, a Python `subprocess` forwarder and a `clap` subcommand with help and version disabled each printed output identical to the direct call, with the same exit code, for `--help`, `run --help`, `--version`, `wait --help`, `doctor -h`, `login --help` and a usage error (`run --bogus`, exit 2).
2. **Exit codes survive forwarding.** A free failing child, `ANTHROPIC_API_KEY=x rhand run -H claude --require-billing subscription --json hi` (refused before launch, nothing spent), gave exit `1`, `.status` `failed`, `failure.class` `billing_mismatch`, directly and through the shell forwarder. With `rhand` off `PATH` the shell forwarder printed its message and exited 127.
3. **Hosted setup and refusals** are the real outputs quoted in sections 2 to 4: the umask 002 refusal, the missing-`HOME` and personal-`HOME` refusals, a locator in a personal home, the `host_locator_override`, `host_cwd_personal`, `host_settings_conflict` and `host_not_logged_in` runs, the claude ancestor exclusion through `/context`, a clean child environment, the Python and Rust mounts.

Not run here: any paid call, and any real login. To repeat any of it, point `RHAND_HOST` at a host file whose `HOME`, `store` and locators are empty directories you created, and run the command shown.
