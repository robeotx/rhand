//! Argument definitions (clap derive). No behavior lives here except small
//! value parsers; commands/* implement each subcommand.

use clap::{Args, Parser, Subcommand, ValueEnum};
use rhand_core::{Billing, Perms};
use std::path::PathBuf;

fn parse_run_status(value: &str) -> Result<rhand_core::Status, String> {
    serde_json::from_value(serde_json::Value::String(value.replace('-', "_")))
        .map_err(|_| "--status expects succeeded, failed, cancelled or timed_out".into())
}

pub fn nonempty_run_id(value: &str) -> Result<String, String> {
    if value.trim().is_empty() {
        Err("run id is empty. Find a run id with `rhand runs`".into())
    } else {
        Ok(value.to_string())
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "rhand",
    version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("RHAND_BUILD_COMMIT"), ")"),
    about = "Run any coding agent you already pay for (Claude Code, Codex, agy (Gemini), Muse, Cursor, declared CLIs) or use call for a direct API request.",
    long_about = "Run any coding agent you already pay for (Claude Code, Codex, agy (Gemini), Muse, Cursor, declared CLIs) \
or use call for a direct API request.\n\n\
Exit codes: 0 succeeded or detached supervisor ready, 1 failed, 2 usage/config error, 124 timed out, 130 cancelled, 75 wait timed out or stalled (run still going; also `send --wait` still in flight), 76 `wait --mail` found mail for you (nothing settled). Doctor --probe: 0 only if all succeeded; 1 if any probe did not succeed.\n\
JSON shapes: rhand.run_result/v1 (results), rhand.event/v1 (events), rhand.message/v1 (mailbox messages).\n\
Env: RHAND_HOME (run store parent; default: $XDG_STATE_HOME/rhand or ~/.local/state/rhand; runs in RHAND_HOME/runs), RHAND_CONFIG (config file), RHAND_NO_USER_CONFIG=1 (built-ins only; also ignores RHAND_CONFIG), RHAND_<ID>_BIN (binary override), RHAND_HOST (absolute host-file path: run in that hosted environment).",
    after_help = "Agents: run `rhand guide` once (task table, what to trust in a RunResult, gotchas), and \
`rhand schema run-result|event|run-state|transcript|message|wait-condition|wait-event|usage` for the exact JSON Schema of each output. To steer a run mid-flight: start it with `rhand run --mailbox --detach`, then `rhand send <RUN_ID> \"...\"` (see `rhand send --help`)."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Check Muse's sandbox or guide its one-time, path-scoped OS setup.
    Setup {
        #[command(subcommand)]
        command: SetupCommand,
    },
    /// Run a prompt on a harness. Prompt from the argument, or stdin when it is '-' or absent (non-TTY).
    #[command(
        long_about = "Run a prompt on a harness. Prompt from the argument, or stdin when it is '-' or absent (non-TTY).\n\n\
Text mode prints only the final text on stdout, plus one stderr footer line:\n  \
rhand: run <id> <status> in <secs>s (<harness> <requested> -> <served|?>)\n\
--json prints the RunResult (rhand.run_result/v1); failed runs carry failure + failure_hint.\n\
Several -c fan out in parallel: text mode prints one '== <preset> (<harness> <model>) <status> ==' block each; --json prints a JSON array.\n\n\
Example presets: -c haiku-fast (Claude), -c codex-mini (Codex). See `rhand list presets`.\n\n\
--mailbox keeps the agent's input open so `rhand send <RUN_ID> \"...\"` can steer or queue messages into it while it works (claude, codex, agy in yolo, or a declared harness with a [mailbox] table; other harnesses exit 2). \
Mailbox input closes at the first proven idle point with no outstanding agent mail. Claude can keep running after that. Use --detach to get the run id, check closure with `rhand status <RUN_ID>`, and wait for settlement with `rhand wait <RUN_ID>`. After settlement, a run with a native session ID on a harness that supports resume (claude/codex/agy) can continue with `rhand run --resume <native_session_id> --mailbox ...`."
    )]
    Run(RunArgs),
    /// Send one stateless request to an API provider. Preview with `rhand call describe`.
    #[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
    Call(CallArgs),
    /// Show a run's state (JSON; --brief for one compact line).
    Status {
        #[arg(value_parser = nonempty_run_id)]
        run_id: String,
        /// Print JSON (the default).
        #[arg(long)]
        json: bool,
        /// One compact text line instead of JSON.
        #[arg(long, conflicts_with_all = ["json", "fields"])]
        brief: bool,
        /// Project JSON to these top-level keys, in this order.
        #[arg(long, value_delimiter = ',', value_name = "KEY[,KEY...]")]
        fields: Vec<String>,
    },
    /// Wait for the first run to settle or one local event (--event).
    #[command(
        override_usage = "rhand wait [OPTIONS] <RUN_ID>...\n       rhand wait --event <FILE> [--timeout <SECS>] [--json]",
        long_about = "Wait for the FIRST of one or several runs to settle and print that run's RunResult JSON.\n\
The exit code mirrors that run. Wait for all: loop over `rhand wait <id>`.\n\
Settled results are always JSON. Exit 75 means timeout or stalled; with --json, the JSON outcome is still_running or stalled, respectively.\n\n\
Idle detection polls the size and mtime of stdout.native and stderr.log once a second,\n\
alongside run status. Only native output counts; rhand's own notices do not.\n\
At wait start, existing silence counts from the last native-output mtime, or request creation before any output.\n\
Stalled means no native output, not hung: long reasoning phases are quiet too.\n\
Timeout and stalled outcomes never cancel or kill any run.\n\n\
--mail also returns, with exit 76 and {\"outcome\":\"mail\",\"run_id\":...,\"messages\":[...]}, when a listed run has pending mail for you \
(its agent ran `rhand send caller \"...\"`). Nothing is changed and the run keeps going; read the mail with `rhand inbox <RUN_ID> --take`, then wait again. \
A settled result always wins over mail.\n\n\
Event exits: 0 ready; 75 deadline without readiness; 1 check/observation error;\n\
2 invalid request; 130 interrupted. 76 is run-mode mail; 124 is a run timeout.\n\n\
Block once, never poll; for long waits, checkpoint and end your turn.\n\
Use a timeout within your harness's verified tool limit. If it may exceed that\n\
limit, tell your caller what you are waiting for and leave continuation to it.\n\
This command does not arrange a wake after you end your turn.\n\n\
Example condition files:\n  {\"schema\":\"rhand.wait_condition/v1\",\"kind\":\"file\",\"path\":\"/work/approval.ready\"}\n  \
{\"schema\":\"rhand.wait_condition/v1\",\"kind\":\"command\",\"argv\":[\"/work/check-ready\"]}"
    )]
    Wait {
        /// Existing run-wait mode; first settled result wins. Required unless --event is present.
        #[arg(required_unless_present = "event", conflicts_with = "event", num_args = 1.., value_name = "RUN_ID", value_parser = nonempty_run_id)]
        run_id: Vec<String>,
        #[arg(long, value_name = "FILE", conflicts_with_all = ["run_id", "mail", "idle_after"],
            help = "Block on one condition from a UTF-8 JSON file, read once",
            long_help = "Block on one condition from a UTF-8 JSON file, read once.\n\
Kinds: file (regular file exists), command (argv exits 0).\n\
Command exit 1 means not ready; other exits are errors.\n\
No model calls by rhand while this process waits.\n\
Command checks run about once a second; keep them local\n\
and cheap. They execute as the CLI caller's Unix user.\n\
Relative paths use this invocation's cwd. Bare command\n\
names use this invocation's PATH, frozen at admission;\n\
program names containing '/' resolve against cwd.\n\
Command environment is this waiter's effective environment,\n\
captured once; no new env or permission override is added.")]
        event: Option<PathBuf>,
        /// Stop after SECS; never cancel a watched run or event producer. Event mode requires >=1; omitted means wait until ready or interrupted. Owned checks stop before return; cleanup can add up to 3 seconds.
        #[arg(long, value_name = "SECS")]
        timeout: Option<u64>,
        /// Run mode only: return stalled (exit 75; run keeps running) after SECS without native output.
        #[arg(long, value_name = "SECS", value_parser = clap::value_parser!(u64).range(1..))]
        idle_after: Option<u64>,
        /// Event mode: one rhand.wait_event/v1 JSON outcome. Run mode: existing JSON/idle behavior.
        #[arg(long)]
        json: bool,
        /// Run mode only: also return 76 when a listed run has pending mail for you (see `rhand send --help`).
        #[arg(long)]
        mail: bool,
    },
    /// Put a message in a run's mailbox (steer a run mid-flight, or write to your caller).
    #[command(long_about = SEND_HELP)]
    Send(SendArgs),
    /// List, read, cancel or re-mode the messages in a run's mailbox.
    #[command(long_about = INBOX_HELP)]
    Inbox(InboxArgs),
    /// Record a cooperative claim on running or settled runs, with no change to routing or access.
    Adopt {
        #[arg(required = true, num_args = 1.., value_name = "RUN_ID", value_parser = nonempty_run_id)]
        run_id: Vec<String>,
        /// Optional reason to keep with the claim.
        #[arg(long)]
        reason: Option<String>,
    },
    /// Cancel a running run (CancelOutcome JSON; cancellation is asynchronous).
    #[command(
        long_about = "Cancel a running run. Prints CancelOutcome JSON with outcome:\n  \
cancel_requested  SIGTERM sent to the run; it settles as cancelled shortly (poll: rhand wait <id>)\n  \
orphan_reaped     supervisor was gone; its child process group was killed\n  \
too_late          the run had already settled (nothing to cancel)\n  \
not_running       the run never started a child\n  \
abandoned_settled supervisor and child were both gone; rhand settled the run as failed/harness_crash\n  \
identity_mismatch the live pid/group is not provably this run's (pid reuse, other boot, leaderless group); rhand refused to signal it (see message)\n\n\
Exit codes without --wait: 0 for every outcome above (a usage error, e.g. unknown run id, is 2).\n\
With --wait SECS: blocks until the run settles and prints its RunResult; the exit code mirrors its status \
(130 cancelled, 0 succeeded, 1 failed, 124 timed out), or 75 if it is still running after SECS."
    )]
    Cancel {
        #[arg(value_parser = nonempty_run_id)]
        run_id: String,
        /// Accepted for symmetry; cancel always prints JSON.
        #[arg(long)]
        json: bool,
        /// Wait up to SECS for the run to settle, then print its RunResult.
        #[arg(long, value_name = "SECS")]
        wait: Option<u64>,
    },
    /// Linux systemd only. Freezes a managed independent run and verified safe-run siblings. Other external work is outside this command.
    #[command(hide = true)]
    Freeze {
        /// Full canonical run ID.
        run_id: String,
        /// Print the freeze receipt as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Print a run's events as NDJSON (rhand.event/v1).
    #[command(
        long_about = "Print a run's events as NDJSON (rhand.event/v1), one per line.\n\n\
Event types (field \"type\"): run_started, session_started, user_message, assistant_text, text_delta, thinking, \
tool_call, tool_result, usage, retry, error, notice, turn_completed, unknown, run_finished.\n\
Without --follow this is a snapshot: a live run may add more (check `rhand status <id>`).\n\
Undecodable event lines (e.g. written by a newer rhand) are skipped and counted on stderr.\n\n\
--native reads the stored, already-redacted stdin.native, stdout.native and stderr.log.\n\
Text output groups lines in labelled stream sections: > stdin, < stdout, ! stderr.\n\
There is no recorded cross-stream ordering; sections may repeat with --follow.\n\
--native --json emits {dir,seq,line} per line: dir is stdin/stdout/stderr, seq is the\n\
1-based line number within that file, not a global sequence. Missing files add no lines.\n\
Only recorded stdin is shown (duplex/mailbox runs); one-shot input is not reconstructed."
    )]
    Logs {
        #[arg(value_parser = nonempty_run_id)]
        run_id: String,
        /// Print NDJSON (default for events; opt-in for --native).
        #[arg(long)]
        json: bool,
        /// Show stored native lines instead of normalized events.
        #[arg(long)]
        native: bool,
        /// Keep printing new lines until the run settles.
        #[arg(short, long)]
        follow: bool,
        /// Drop `notice` events (e.g. hook chatter).
        #[arg(long, conflicts_with = "native")]
        no_notices: bool,
    },
    /// Print a settled run's RunResult JSON.
    Result {
        #[arg(value_parser = nonempty_run_id)]
        run_id: String,
        /// Accepted for symmetry; result always prints JSON.
        #[arg(long)]
        json: bool,
    },
    /// List runs (JSON by default, --brief for compact lines, --mine for this session's launches and latest adoptions).
    Runs {
        /// Inclusive run creation time: RFC3339, YYYY-MM-DD (UTC), or 24h/7d.
        #[arg(long)]
        since: Option<String>,
        /// Exact harness ID (not a substring of cwd or other fields).
        #[arg(long)]
        harness: Option<String>,
        /// Terminal status: succeeded, failed, cancelled, timed_out.
        #[arg(long, value_parser = parse_run_status)]
        status: Option<rhand_core::Status>,
        /// Print JSON lines (the default).
        #[arg(long)]
        json: bool,
        /// One compact text line per run instead of JSON.
        #[arg(long, conflicts_with_all = ["json", "fields"])]
        brief: bool,
        /// Project JSON to these top-level keys, in this order.
        #[arg(long, value_delimiter = ',', value_name = "KEY[,KEY...]")]
        fields: Vec<String>,
        /// Match the exact launcher caller.session_id.
        #[arg(long, value_name = "ID")]
        caller_session: Option<String>,
        /// Match this launching session or its latest adoption, using the caller environment.
        #[arg(long, conflicts_with = "caller_session")]
        mine: bool,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Match every caller tag (repeatable K=V; conflicting values match nothing).
        #[arg(long = "tag", value_name = "K=V", value_parser = parse_kv)]
        tags: Vec<(String, String)>,
        /// Match this exact resolved request directory.
        #[arg(long, value_name = "DIR")]
        cwd: Option<PathBuf>,
        /// Match this resolved directory and descendants, on path-component boundaries.
        #[arg(long, value_name = "DIR", conflicts_with = "cwd")]
        cwd_prefix: Option<PathBuf>,
    },
    /// Sum reported tokens and costs from the rhand run store (native sessions outside rhand are excluded).
    Usage {
        /// Inclusive run creation time: RFC3339, YYYY-MM-DD (UTC), or 24h/7d.
        #[arg(long)]
        since: Option<String>,
        /// Composite grouping; repeat harness|model|session|caller|tag:<key>.
        #[arg(long = "by")]
        by: Vec<rhand_runtime::ledger::GroupBy>,
        #[arg(long)]
        json: bool,
    },
    /// Read native session stores (live and historical share one event vocabulary).
    Sessions {
        #[command(subcommand)]
        command: SessionsCommand,
    },
    /// Preview resolved settings and checks. A local probe can run. No model request or run record. Refusals exit 2. Argument and config errors can precede JSON output.
    Describe(DescribeArgs),
    /// List harnesses, presets, models, routes, roles or personas. JSON includes retired entries.
    List {
        what: ListWhat,
        #[arg(long)]
        json: bool,
        /// With `harnesses`: print a complete commented [harnesses.<id>] TOML template for a declared CLI.
        #[arg(long)]
        template: bool,
    },
    /// Check harness availability for free, or probe explicitly named model aliases (paid).
    /// Without --probe: exit 0 if any harness is ready, else 1. With --probe: exit 0
    /// only if all probes succeeded; exit 1 if any probe did not succeed. Usage/config errors exit 2.
    /// Each probe runs in a fresh temporary git repository, removed afterwards; caller cwd is untouched.
    Doctor {
        /// Paid: run 'Reply with exactly OK' once per named alias, using normal route,
        /// billing and permission resolution. Never downgrades the model; no sweep.
        #[arg(
            long,
            value_name = "ALIAS[,ALIAS...]",
            value_delimiter = ',',
            num_args = 0..=1,
            default_missing_value = ""
        )]
        probe: Option<Vec<String>>,
        /// Effort for the named probes (requires --probe).
        #[arg(short = 'e', long, requires = "probe")]
        effort: Option<String>,
        /// JSON RunResult array for probes; availability report without --probe.
        #[arg(long)]
        json: bool,
    },
    /// Log in to a harness inside the hosted environment (RHAND_HOST only).
    #[command(
        long_about = "Run the harness's own login inside the hosted environment (RHAND_HOST), then print its native login status line.\n\n\
The login lands in the environment's own HOME and locators, never your personal ones, and is refused (exit 2) in personal mode. \
The terminal is attached and the native exit code is mirrored. Arguments after -- go to the native login command, e.g. `rhand login codex -- --device-auth` on a headless machine. \
rhand never opens or prints the credential. Harnesses without a login command (api, cursor, a declared harness without `login = [...]`) exit 2."
    )]
    Login {
        /// Harness id (e.g. claude, codex, muse, or a declared harness).
        harness: String,
        /// Arguments passed to the native login command.
        #[arg(last = true, value_name = "NATIVE_ARGS")]
        native_args: Vec<String>,
    },
    /// Serve the rhand core as MCP tools over stdio.
    #[command(
        long_about = "Serve the rhand core as MCP tools over stdio (newline-delimited JSON-RPC 2.0).\n\n\
Selected tools (use tools/list for the active catalog):\n  \
rhand_run       run a task and block up to wait_secs (default 600); returns the RunResult or {outcome: still_running, run_id}\n  \
rhand_start     return {run_id, run_dir} after supervisor readiness
  rhand_call      foreground API request
  rhand_send      deliver a message, separate from run completion
  rhand_inbox     inspect mail\n  \
rhand_status    lifecycle state of a run\n  \
rhand_wait      block up to wait_secs for a run to settle\n  \
rhand_cancel    request cancellation\n  \
rhand_result    stored RunResult of a settled run (never blocks)\n  \
rhand_list      harnesses, presets, models, routes, personas, runs\n  \
rhand_logs      a run's events after a seq (live progress)\n  \
rhand_sessions  list/show native session transcripts\n\n\
Pattern: rhand_run for short tasks (blocking); rhand_start + rhand_wait for long tasks or fan-out \
(start several, then wait each). A wait timeout never cancels a run.\n\n\
Permission ceiling: rhand_run/rhand_start requests whose perms (after preset resolution) exceed the ceiling are \
refused with isError and a message naming it. Default workspace-write; raise it only as the operator: \
--max-perms yolo here, or [mcp] max_perms in ~/.config/rhand/config.toml (project .rhand.toml cannot). \
Below a yolo ceiling, perms \"native\" (the harness's own default, which rhand cannot bound) is refused when explicit and replaced by the ceiling level, with a warning, when omitted or set by a preset; \
a ceiling of native is invalid and the server will not start.\n\n\
Client config:\n  {\"mcpServers\":{\"rhand\":{\"command\":\"rhand\",\"args\":[\"mcp\"]}}}"
    )]
    Mcp {
        /// Enable reading and writing the local feedback journal. Feedback stays on this machine.
        #[arg(long)]
        local_feedback: bool,
        /// Permission ceiling for MCP-requested runs (read-only, workspace-write, yolo; native is rejected at startup).
        /// Overrides [mcp] max_perms from the user config; default workspace-write.
        #[arg(long, value_name = "PERMS")]
        max_perms: Option<Perms>,
    },
    /// Print the agent guide (crates/rhand-cli/AGENT-GUIDE.md, embedded): task table, RunResult trust rules, gotchas.
    Guide,
    /// Record local feedback about using rhand (text, report file, or stdin).
    #[command(hide = true)]
    Feedback(crate::commands::feedback::Args),
    /// Print a generated JSON Schema. Its absolute $id is separate from any instance schema field.
    Schema {
        /// Accepted for symmetry; schema always prints JSON.
        #[arg(long)]
        json: bool,
        /// Which shape.
        #[arg(value_enum)]
        what: SchemaWhat,
    },
    /// Detached runner entry (internal).
    #[command(name = "__supervise", hide = true)]
    Supervise {
        #[arg(value_parser = nonempty_run_id)]
        run_id: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum SessionsCommand {
    /// List native sessions (SessionRef JSON lines, newest first).
    List {
        /// Accepted for symmetry; sessions list always prints JSON lines.
        #[arg(long)]
        json: bool,
        /// Only this harness (default: every harness with a session reader).
        #[arg(short = 'H', long)]
        harness: Option<String>,
        /// Max sessions (0 = no limit).
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Only sessions whose cwd equals this path.
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// Show one session by native id (or unique prefix) or by file path.
    Show {
        id_or_path: String,
        /// Harness to search / that wrote the file (inferred from ~/.claude, ~/.codex, ~/.gemini paths).
        #[arg(short = 'H', long)]
        harness: Option<String>,
        /// Emit the Transcript JSON instead of text (same as --format json).
        #[arg(long)]
        json: bool,
        /// Output format: text (default; lines over 1200 chars are truncated with a marker), md (Markdown), uas (UAS JSONL), json (Transcript JSON; always complete).
        #[arg(long, value_enum)]
        format: Option<SessionFormat>,
        /// Include unrecognized native records (hidden by default in text).
        #[arg(long)]
        all: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SchemaWhat {
    /// rhand.run_result/v1 (run --json, wait, result)
    RunResult,
    /// rhand.event/v1 (logs, run --stream)
    Event,
    /// rhand.run_state/v1 (status, runs)
    RunState,
    /// rhand.transcript/v1 (sessions show --format json)
    Transcript,
    /// rhand.message/v1 (send --json, inbox --json)
    Message,
    /// rhand.wait_condition/v1 (wait --event input)
    WaitCondition,
    /// rhand.wait_event/v1 (wait --event outcome)
    WaitEvent,
    /// Token/cost rollup (rhand.usage/v1).
    Usage,
}

impl SchemaWhat {
    /// The name rhand_runtime::schemas() uses.
    pub fn key(self) -> &'static str {
        match self {
            SchemaWhat::RunResult => "run-result",
            SchemaWhat::Event => "event",
            SchemaWhat::RunState => "run-state",
            SchemaWhat::Transcript => "transcript",
            SchemaWhat::Message => "message",
            SchemaWhat::WaitCondition => "wait-condition",
            SchemaWhat::WaitEvent => "wait-event",
            SchemaWhat::Usage => "usage",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SessionFormat {
    Text,
    Md,
    Uas,
    Json,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ListWhat {
    Harnesses,
    Presets,
    Models,
    Routes,
    Roles,
    Personas,
}

/// Flags that shape the request (shared by `run` and `describe`).
#[derive(Debug, Args, Clone, Default)]
pub struct TargetArgs {
    /// Run /bin/sh -c COMMAND after settlement, with result JSON on stdin; no hook time limit.
    /// Overrides the operator's [defaults].on_settle. Hook failure does not change the result.
    #[arg(long, value_name = "COMMAND")]
    pub on_settle: Option<String>,
    /// Explicitly disable Muse's sandbox; recorded with its source (Muse only).
    #[arg(long)]
    pub disable_sandbox: bool,
    /// Stop on native last-request input >= TOKENS (includes cache); requires --context-enforcement.
    #[arg(long, value_name = "TOKENS", requires = "context_enforcement", value_parser = clap::value_parser!(u64).range(1..))]
    pub context_max_input: Option<u64>,
    /// Required control level: reactive_interrupt (codex --mailbox), refuse_new_turn or request_gate (unsupported; never downgraded).
    #[arg(long, value_name = "LEVEL", requires = "context_max_input", value_parser = ["reactive_interrupt", "refuse_new_turn", "request_gate"])]
    pub context_enforcement: Option<String>,
    /// Preset (repeatable: several -c fan out the same prompt in parallel; one labelled block each, or a JSON array with --json).
    #[arg(short = 'c', long = "preset", value_name = "PRESET")]
    pub presets: Vec<String>,
    /// User-configured run settings and resume context advice (see rhand list roles).
    #[arg(long, value_name = "NAME", conflicts_with = "presets")]
    pub role: Option<String>,
    /// Harness id (claude, codex, agy, muse, cursor or a declared one; see `rhand list harnesses`).
    #[arg(short = 'H', long)]
    pub harness: Option<String>,
    /// Model id or alias (see `rhand list models`).
    #[arg(short, long)]
    pub model: Option<String>,
    /// Native effort level (see `rhand list harnesses --json` for each harness's vocabulary).
    #[arg(short, long)]
    pub effort: Option<String>,
    /// read-only excludes user MCP by default and refuses harnesses with unverified MCP isolation.
    /// native: pass no permission flags. Claude read-only = --permission-mode plan with Bash, Read, Glob and Grep, including with --allow-mcp. Caller arguments follow the fixed forms linked in rhand guide. Bash stays available by default, without a rhand OS sandbox or network block. Claude workspace-write = --permission-mode acceptEdits (edits allowed; shell needing approval is denied in -p); yolo = --dangerously-skip-permissions (bypass permission checks).
    /// Codex: read-only = --sandbox read-only (read-only shell); workspace-write = --sandbox workspace-write (workspace writes); yolo = --dangerously-bypass-approvals-and-sandbox (unsandboxed shell). Resume uses -c sandbox_mode=... for sandbox levels. See rhand describe for argv.
    #[arg(long)]
    pub perms: Option<Perms>,
    /// Requires explicit authority. Permits configured MCP servers outside read-only shell/file restrictions. Records MCP isolation as none.
    #[arg(long)]
    pub allow_mcp: bool,
    /// Disable retained permission to use configured MCP servers when resuming.
    #[arg(long, conflicts_with = "allow_mcp")]
    pub no_allow_mcp: bool,
    /// Permit the harness's native web search and fetch tools (claude: --allowedTools WebSearch WebFetch, refused with --perms read-only; codex: -c web_search="live"; unsupported harnesses refuse before spawn).
    #[arg(long)]
    pub allow_web: bool,
    /// Disable Codex native web search (omission uses the Codex default), or clear retained web permission on resume for other harnesses.
    #[arg(long, conflicts_with = "allow_web")]
    pub no_allow_web: bool,
    /// Persona name (see `rhand list personas`).
    #[arg(short = 'a', long)]
    pub persona: Option<String>,
    /// Provider/billing route (see `rhand list routes`).
    #[arg(long)]
    pub route: Option<String>,
    /// JSON Schema for the answer. Unsupported harnesses fail before launch (unsupported).
    /// On success rhand validates structured_output or JSON parsed from final_text.
    /// A mismatch keeps the output and fails with protocol_error / schema_mismatch.
    #[arg(long, value_name = "FILE")]
    pub schema: Option<PathBuf>,
    /// Native session id to continue.
    #[arg(long, value_name = "ID")]
    pub resume: Option<String>,
    /// Continue a prior rhand run with its retained policy; explicit overrides are reported.
    #[arg(long, value_name = "RUN_ID", value_parser = nonempty_run_id, conflicts_with = "resume")]
    pub resume_run: Option<String>,
    /// Kill the run after SECS (status timed_out, exit 124).
    #[arg(long, value_name = "SECS")]
    pub timeout: Option<u64>,
    /// Remove the run's wall-clock limit (default 3600 seconds); watchdogs still apply.
    #[arg(long, conflicts_with = "timeout")]
    pub no_timeout: bool,
    /// Kill the run if the harness prints no stdout line within SECS of spawn (failed, class timeout, native_code first_event).
    #[arg(long, value_name = "SECS", value_parser = clap::value_parser!(u64).range(1..))]
    pub first_event_timeout: Option<u64>,
    /// Kill the run after SECS with no stdout/stderr output (failed, class timeout, native_code idle).
    #[arg(long, value_name = "SECS", value_parser = clap::value_parser!(u64).range(1..))]
    pub idle_timeout: Option<u64>,
    /// Require billing (subscription, coding_plan, api_credits, payg). A route declaration may suffice.
    /// Known conflicts refuse launch. Later contradictory evidence can fail the run after work has begun.
    #[arg(long, value_name = "BILLING", value_parser = parse_billing)]
    pub require_billing: Option<Billing>,
    /// Require the served model to match the requested one (alias served_match globs, else the
    /// exact id). Refused before spawn when the harness cannot report it (codex); otherwise an
    /// absent or different served model settles failed/model_mismatch (outputs kept), exit 1.
    #[arg(long)]
    pub strict_model: bool,
    /// Disable retained strict served-model matching when resuming.
    #[arg(long, conflicts_with = "strict_model")]
    pub no_strict_model: bool,
    /// Working directory for the harness.
    #[arg(long, value_name = "DIR")]
    pub cwd: Option<PathBuf>,
    /// Extra env for the harness child (repeatable).
    #[arg(long = "env", value_name = "K=V", value_parser = parse_kv)]
    pub env: Vec<(String, String)>,
    /// Caller label carried into the result (repeatable).
    #[arg(long = "tag", value_name = "K=V", value_parser = parse_kv)]
    pub tags: Vec<(String, String)>,
    /// Prompt text, or '-' for stdin.
    pub prompt: Option<String>,
    /// Native args appended verbatim (after a literal `--`).
    #[arg(last = true, value_name = "NATIVE_ARGS")]
    pub extra_args: Vec<String>,
}

#[derive(Debug, Subcommand)]
pub enum SetupCommand {
    /// Check sandbox readiness. Linux setup grants one canonical Muse directory/muse-bin-* prefix.
    Muse {
        /// Print the binary, canonical directory/prefix, profile and commands without changing anything.
        #[arg(long)]
        dry_run: bool,
        /// Show the full sandbox plan during setup.
        #[arg(long)]
        verbose: bool,
        /// Remove the directory/prefix profile; retained legacy exact grants need separate removal.
        #[arg(long)]
        remove: bool,
        /// Return the plan and needs_admin instead of prompting for sudo.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Args, Clone)]
pub struct LaunchArgs {
    /// Request background execution with inherited custody by default. Detached exit 0 means supervisor ready. Use wait for the outcome and result for failure details. A preview never starts a supervisor.
    #[arg(long)]
    pub detach: bool,
    /// Use an independent, memory-bounded systemd user scope (requires --detach); ancestor descendant-sweep cleanup still applies.
    /// Keep inherited custody when the enclosing scope is a security boundary; scope-only restrictions can be lost.
    #[arg(long, requires = "detach")]
    pub own_scope: bool,
    /// Operator-allocated per-run memory maximum in MiB. Required with --own-scope; not an aggregate budget.
    #[arg(long, requires = "own_scope", value_parser = clap::value_parser!(u64).range(1..=17592186044415))]
    pub scope_memory_mib: Option<u64>,
    /// Operator-allocated per-run swap maximum in MiB (0 disables swap). Required with --own-scope.
    #[arg(long, requires = "own_scope", value_parser = clap::value_parser!(u64).range(0..=17592186044415))]
    pub scope_swap_mib: Option<u64>,
    /// Keep the agent's input open so `rhand send <RUN_ID>` can steer or queue messages into the run (claude, codex, agy in yolo, declared harness with [mailbox]; others exit 2).
    #[arg(long)]
    pub mailbox: bool,
    /// Prefix agent-bound mail with observed sender attribution for this run.
    #[arg(long, requires = "mailbox")]
    pub mail_envelope: bool,
    /// Disable the retained mailbox when continuing a prior run.
    #[arg(long, conflicts_with = "mailbox")]
    pub no_mailbox: bool,
}

#[derive(Debug, Args, Clone)]
pub struct RunArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    /// Continue despite the configured prior-input ceiling. Recorded for this resumption.
    #[arg(long)]
    pub resume_over_ceiling: bool,
    /// Print the RunResult JSON.
    #[arg(long, conflicts_with = "stream")]
    pub json: bool,
    /// Print each event as an NDJSON line, then the RunResult line.
    #[arg(long, conflicts_with = "detach")]
    pub stream: bool,
    #[command(flatten)]
    pub launch: LaunchArgs,
    /// Fan-out (several -c): at most N runs at once; launches are staggered by 150ms.
    #[arg(long, value_name = "N", default_value_t = 4, value_parser = clap::value_parser!(u64).range(1..))]
    pub max_parallel: u64,
}

#[derive(Debug, Args)]
pub struct CallArgs {
    #[command(subcommand)]
    pub command: Option<CallCommand>,
    #[command(flatten)]
    pub target: CallTarget,
}

#[derive(Debug, Subcommand)]
pub enum CallCommand {
    /// Preview local admission without sending an API request. Missing configuration can fail before JSON output.
    Describe(CallTarget),
}

#[derive(Debug, Args)]
pub struct CallTarget {
    /// Name of a route for the api adapter. See `rhand list routes`.
    #[arg(long, required = true)]
    pub provider: Option<String>,
    /// Native provider model ID, passed as given. Defaults to the route's model.
    #[arg(short, long)]
    pub model: Option<String>,
    /// Provider reasoning effort.
    #[arg(short, long)]
    pub effort: Option<String>,
    /// JSON Schema file for the response.
    #[arg(long, value_name = "FILE")]
    pub schema: Option<PathBuf>,
    /// System prompt.
    #[arg(long)]
    pub system: Option<String>,
    /// Override the provider's maximum output-token setting.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    pub max_tokens: Option<u64>,
    /// Merge a JSON object into the request body. Provider tools and rhand-owned fields are refused.
    #[arg(long, value_name = "JSON")]
    pub body: Option<String>,
    /// Require this billing class. A declaration can suffice. Later failure can follow a billable request.
    #[arg(long, value_parser = parse_billing)]
    pub require_billing: Option<Billing>,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
    /// Start in the background. Exit 0 means supervisor ready. Use wait and result for the outcome.
    #[arg(long)]
    pub detach: bool,
    /// Wall-clock timeout in seconds.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    pub timeout: Option<u64>,
    /// Attach tags to the call and its result.
    #[arg(long = "tag", value_name = "K=V", value_parser = parse_kv)]
    pub tags: Vec<(String, String)>,
    /// Run a local shell hook after the result is persisted.
    #[arg(long)]
    pub on_settle: Option<String>,
    /// Prompt text or '-' to read stdin.
    pub prompt: Option<String>,
}

#[derive(Debug, Args, Clone)]
pub struct DescribeArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    /// Accepted for symmetry. Resolved plans print JSON. Argument and config errors can occur before a plan exists.
    #[arg(long)]
    pub json: bool,
    #[command(flatten)]
    pub launch: LaunchArgs,
    #[arg(long, hide = true, alias = "resume-over-ceiling")]
    pub stream: bool,
    #[arg(long, hide = true)]
    pub max_parallel: Option<String>,
}

/// Delivery mode for `rhand send --mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum MailModeArg {
    /// Steer into an active turn, or start a turn if idle (default).
    Auto,
    /// Into the active turn now (claude: at its next tool boundary).
    Steer,
    /// After the current turn ends.
    Queue,
    /// Interrupt the current turn, then start one with this message.
    Restart,
}

impl MailModeArg {
    pub fn mode(self) -> rhand_runtime::mailbox::MailMode {
        use rhand_runtime::mailbox::MailMode;
        match self {
            MailModeArg::Auto => MailMode::Auto,
            MailModeArg::Steer => MailMode::Steer,
            MailModeArg::Queue => MailMode::Queue,
            MailModeArg::Restart => MailMode::Restart,
        }
    }
}

#[derive(Debug, Args, Clone)]
pub struct SendArgs {
    /// Run id (a unique prefix works), or the word `caller` from inside a run.
    #[arg(value_name = "RUN_ID|caller", value_parser = nonempty_run_id)]
    pub target: String,
    /// The message, or '-' to read it from stdin (also read from stdin when absent and stdin is not a TTY).
    pub text: Option<String>,
    /// Delivery mode.
    #[arg(long, value_enum, default_value_t = MailModeArg::Auto)]
    pub mode: MailModeArg,
    /// Idempotency key: a retry with the same key, text and mode returns the first message.
    #[arg(long, value_name = "K")]
    pub key: Option<String>,
    /// Block up to SECS until the message is consumed (exit 0), failed/cancelled/unknown (1), or SECS pass with it still in flight (75; never withdrawn).
    #[arg(long, value_name = "SECS")]
    pub wait: Option<u64>,
    /// Print the message as JSON (rhand.message/v1 plus `duplicate`).
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args, Clone)]
pub struct InboxArgs {
    /// Run id (a unique prefix works). Default: $RHAND_RUN_ID, the run you are inside.
    #[arg(value_name = "RUN_ID", value_parser = nonempty_run_id)]
    pub run_id: Option<String>,
    /// Print the pending mail the run's agent sent to its caller, and mark it consumed.
    #[arg(long, conflicts_with_all = ["cancel", "steer"])]
    pub take: bool,
    /// Withdraw a message that is still pending.
    #[arg(long, value_name = "MSG_ID", conflicts_with_all = ["take", "steer"])]
    pub cancel: Option<String>,
    /// Turn a pending queued message into a steer.
    #[arg(long, value_name = "MSG_ID", conflicts_with_all = ["take", "cancel"])]
    pub steer: Option<String>,
    /// Print Message JSON lines (rhand.message/v1) instead of a table.
    #[arg(long)]
    pub json: bool,
}

const SEND_HELP: &str = r#"Put a message in a run's mailbox.

  rhand send <RUN_ID> "text"      to that run's agent. The run must have been started with --mailbox
                                  and still be running; otherwise exit 2 names the fix.
  rhand send caller "text"        from inside a run: to whoever launched you (they read it with
                                  `rhand inbox <your RHAND_RUN_ID> --take` or `rhand wait <id> --mail`).
  rhand send <RUN_ID> -           read the text from stdin.

Prints the message id on stdout (a status line on stderr). --json prints the message
(rhand.message/v1 plus `duplicate`; `rhand schema message`).

Modes (--mode, default auto):
  auto     steer into an active turn, or start a turn if idle.
  steer    into the active turn now (claude: at its next tool boundary).
  queue    after the current turn ends. Stays cancellable (`rhand inbox <RUN_ID> --cancel <MSG_ID>`)
           until delivery starts.
  restart  interrupt the current turn, then start one with this message.

States: pending (cancellable) -> reserved -> sent -> delivered -> consumed; or failed (proved never
delivered), cancelled, or unknown (written, but the run ended before proof; rhand never resends).
A held run settles only when idle with nothing pending, so `rhand wait <RUN_ID>` covers it.

--wait SECS blocks up to SECS seconds until consumed (exit 0), failed/cancelled/unknown (1), or SECS
pass with the message still in flight (75; it is NOT withdrawn). SECS is required: put the text
first (rhand send RUN "text" --wait 60); the text is never taken for SECS.

--key K makes retries safe, even after the run settled: the same key, direction, text and mode returns
the first message and its outcome (duplicate: true); the same key with different text or mode is
key_conflict (exit 2). A deliberate new delivery needs a new key (and may duplicate a message whose
state is unknown).

By default the agent gets the exact text as user input, max 64 KiB. A target launched with
--mail-envelope receives a sender header before the original text. Claude targets refuse original text that starts with
"/" (claude would run it as a slash command); start it with another character. Mail never changes the
target's permissions.

Exit codes: 0 accepted or duplicate (with --wait: consumed); 1 with --wait: failed, cancelled or unknown;
2 refused (no mailbox, closed, owner gone, too large, key conflict, ...); 75 --wait ended with the
message still in flight."#;

const INBOX_HELP: &str = r#"List a run's mailbox (both directions) with each message's state. The run id defaults to
$RHAND_RUN_ID.

  rhand inbox <RUN_ID>                    one line per message: id, direction (agent = to the run's
                                          agent, caller = to whoever launched it), state, mode, text
                                          (shortened to one line; --json has it all)
  rhand inbox <RUN_ID> --json             Message JSON lines (rhand.message/v1; `rhand schema message`)
  rhand inbox <RUN_ID> --take             print the pending mail the run's agent sent to you
                                          (`rhand send caller`) and mark it consumed, so the next
                                          `rhand wait --mail` does not return it
  rhand inbox <RUN_ID> --cancel <MSG_ID>  withdraw a message that is still pending (exit 2
                                          `too_late: <state>` once delivery has started)
  rhand inbox <RUN_ID> --steer <MSG_ID>   turn a pending queued message into a steer (exit 2
                                          `no_change` if it already is one)

Use the full message id that `rhand send` printed. At most one of --take, --cancel, --steer.
Exit 0, or 2 for a refusal."#;

pub fn parse_billing(s: &str) -> Result<Billing, String> {
    match s {
        "subscription" | "coding_plan" | "api_credits" | "payg" => s.parse(),
        _ => Err(format!(
            "expected one of subscription, coding_plan, api_credits, payg; got '{s}'"
        )),
    }
}

pub fn parse_kv(s: &str) -> Result<(String, String), String> {
    match s.split_once('=') {
        Some((k, v)) if !k.is_empty() => Ok((k.to_string(), v.to_string())),
        _ => Err(format!("expected K=V (e.g. FOO=bar), got '{s}'")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(args).unwrap_or_else(|e| panic!("{e}"))
    }

    #[test]
    fn clap_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn run_parses_every_flag_and_native_args() {
        let cli = parse(&[
            "rhand",
            "run",
            "-c",
            "a",
            "-c",
            "b",
            "-H",
            "claude",
            "-m",
            "opus",
            "-e",
            "high",
            "--perms",
            "read-only",
            "-a",
            "reviewer",
            "--route",
            "kimi",
            "--schema",
            "s.json",
            "--resume",
            "abc",
            "--timeout",
            "30",
            "--cwd",
            "/tmp",
            "--env",
            "K=V=W",
            "--tag",
            "t=1",
            "--json",
            "hello",
            "--",
            "--foo",
            "-x",
        ]);
        let Command::Run(r) = cli.command else {
            panic!("not run")
        };
        let t = r.target;
        assert_eq!(t.presets, vec!["a", "b"]);
        assert_eq!(t.harness.as_deref(), Some("claude"));
        assert_eq!(t.perms, Some(Perms::ReadOnly));
        assert_eq!(t.env, vec![("K".into(), "V=W".into())]);
        assert_eq!(t.tags, vec![("t".into(), "1".into())]);
        assert_eq!(t.prompt.as_deref(), Some("hello"));
        assert_eq!(t.extra_args, vec!["--foo", "-x"]);
        assert_eq!(t.timeout, Some(30));
        assert!(r.json && !r.stream && !r.launch.detach);
        assert_eq!(r.max_parallel, 4);
    }

    #[test]
    fn require_billing_and_max_parallel_parse() {
        let Command::Run(r) = parse(&[
            "rhand",
            "run",
            "--require-billing",
            "subscription",
            "--max-parallel",
            "2",
            "x",
        ])
        .command
        else {
            panic!()
        };
        assert_eq!(r.target.require_billing, Some(Billing::Subscription));
        assert_eq!(r.max_parallel, 2);
        assert!(
            Cli::try_parse_from(["rhand", "run", "--require-billing", "unknown", "x"]).is_err()
        );
        assert!(Cli::try_parse_from(["rhand", "run", "--max-parallel", "0", "x"]).is_err());
        let Command::Run(r) = parse(&[
            "rhand",
            "run",
            "--first-event-timeout",
            "5",
            "--idle-timeout",
            "9",
            "x",
        ])
        .command
        else {
            panic!()
        };
        assert_eq!(
            (r.target.first_event_timeout, r.target.idle_timeout),
            (Some(5), Some(9))
        );
        assert!(Cli::try_parse_from(["rhand", "run", "--idle-timeout", "0", "x"]).is_err());
    }

    #[test]
    fn dash_prompt_and_absent_prompt() {
        let Command::Run(r) = parse(&["rhand", "run", "-"]).command else {
            panic!()
        };
        assert_eq!(r.target.prompt.as_deref(), Some("-"));
        let Command::Run(r) = parse(&["rhand", "run"]).command else {
            panic!()
        };
        assert_eq!(r.target.prompt, None);
    }

    #[test]
    fn setup_and_explicit_sandbox_opt_out_parse() {
        assert!(matches!(
            parse(&["rhand", "setup", "muse", "--verbose"]).command,
            Command::Setup {
                command: SetupCommand::Muse { verbose: true, .. }
            }
        ));
        assert!(matches!(
            parse(&["rhand", "setup", "muse", "--dry-run", "--json"]).command,
            Command::Setup {
                command: SetupCommand::Muse {
                    dry_run: true,
                    verbose: false,
                    json: true,
                    remove: false
                }
            }
        ));
        let Command::Describe(args) =
            parse(&["rhand", "describe", "-H", "muse", "--disable-sandbox", "hi"]).command
        else {
            panic!()
        };
        assert!(args.target.disable_sandbox);
    }

    #[test]
    fn bad_kv_and_bad_perms_are_usage_errors() {
        let e = Cli::try_parse_from(["rhand", "run", "--env", "NOEQ", "x"]).unwrap_err();
        assert!(e.to_string().contains("expected K=V"), "{e}");
        let e = Cli::try_parse_from(["rhand", "run", "--perms", "bogus", "x"]).unwrap_err();
        assert!(e.to_string().contains("read-only"), "{e}");
        assert_eq!(e.exit_code(), 2);
    }

    #[test]
    fn json_and_stream_conflict() {
        assert!(Cli::try_parse_from(["rhand", "run", "--json", "--stream", "x"]).is_err());
    }

    #[test]
    fn supervise_is_hidden_but_parses() {
        let Command::Supervise { run_id } = parse(&["rhand", "__supervise", "01J"]).command else {
            panic!()
        };
        assert_eq!(run_id, "01J");
        let help = Cli::command().render_help().to_string();
        assert!(!help.contains("__supervise"));
    }

    #[test]
    fn sessions_and_list_parse() {
        let Command::Sessions {
            command:
                SessionsCommand::Show {
                    id_or_path,
                    harness,
                    json,
                    ..
                },
        } = parse(&["rhand", "sessions", "show", "abc", "-H", "codex", "--json"]).command
        else {
            panic!()
        };
        assert_eq!(
            (id_or_path.as_str(), harness.as_deref(), json),
            ("abc", Some("codex"), true)
        );
        let Command::List { what, json, .. } =
            parse(&["rhand", "list", "models", "--json"]).command
        else {
            panic!()
        };
        assert_eq!(what, ListWhat::Models);
        assert!(json);
    }
}
