//! The adapter seam. A harness adapter is (almost) pure translation:
//!   request  -> native command          (`Harness::command`)
//!   stdout   -> normalized events       (`StreamParser::on_stdout`)
//!   exit     -> honest outcome          (`StreamParser::finish`)
//!   disk     -> historical transcript   (`SessionReader`)
//! The shared supervisor (rhand-runtime) owns processes, env, timeouts, cancel,
//! persistence. Adapters never spawn processes; that is what makes them
//! replay-testable from recorded fixtures.

use crate::error::RhandError;
use crate::held::{HeldCaps, HeldSession, Receipt, TerminalReceipt, WireDir};
use crate::model::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Capability honesty: protocol membership never upgrades `Unverified`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Support {
    Supported,
    Unsupported,
    #[default]
    Unverified,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default, schemars::JsonSchema)]
pub struct Capabilities {
    pub streaming_events: Support,
    pub resume: Support,
    pub output_schema: Support,
    pub persona: Support,
    pub effort: Support,
    pub perms_read_only: Support,
    pub perms_workspace_write: Support,
    pub perms_yolo: Support,
    pub usage: Support,
    pub served_model: Support,
    pub billing_evidence: Support,
    pub session_reader: Support,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct HarnessManifest {
    /// Stable id used on the CLI (`-H claude`).
    pub id: String,
    pub display_name: String,
    /// Executable looked up on PATH when no override is set.
    pub default_binary: String,
    /// Env var that overrides the binary path (e.g. `RHAND_CLAUDE_BIN`). Used by
    /// tests to substitute the mock harness.
    pub binary_env: String,
    /// Native effort vocabulary accepted by this harness (empty = no effort control).
    #[serde(default)]
    pub efforts: Vec<String>,
    /// Ambient env vars that can silently change auth/billing for this harness.
    #[serde(default)]
    pub billing_sensitive_env: Vec<String>,
    pub capabilities: Capabilities,
    /// Args that print the version (e.g. `["--version"]`).
    #[serde(default)]
    pub version_args: Vec<String>,
}

/// Facts the supervisor hands the adapter at launch time.
#[derive(Debug, Clone)]
pub struct LaunchContext {
    /// Resolved executable path.
    pub binary: PathBuf,
    /// The run's directory; adapters may ask for files to be written here.
    pub run_dir: PathBuf,
}

/// A native invocation, fully described. The supervisor executes it verbatim.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CommandSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    /// Payload written to stdin, then stdin is closed. Prefer this over argv
    /// for prompts (no argv length limits, no `ps` leaks).
    pub stdin: Option<String>,
    pub env_set: BTreeMap<String, String>,
    pub env_unset: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// Files to write before spawn (absolute paths, usually under run_dir).
    pub files: Vec<(PathBuf, String)>,
}

/// A free, local sandbox discriminator. The runtime owns execution and caching;
/// adapters only declare argv and a teaching refusal. Never a model invocation.
#[derive(Debug, Clone)]
pub struct SandboxProbe {
    pub command: CommandSpec,
    pub failure: Failure,
    /// False for an availability-only check that cannot verify the native sandbox policy.
    pub verifies_sandbox: bool,
}

/// Stateful per-run translator from native output to normalized events.
pub trait StreamParser: Send {
    /// One native stdout line (without trailing newline) -> zero or more events.
    fn on_stdout(&mut self, line: &str) -> Vec<EventKind>;
    /// One native stderr line. Most adapters only remember it.
    fn on_stderr(&mut self, _line: &str) -> Vec<EventKind> {
        Vec::new()
    }
    /// Called once at process end. MUST NOT report `Succeeded` without terminal
    /// success evidence from the native stream. Exit 0 alone is not evidence.
    fn finish(&mut self, exit: &ExitInfo) -> Outcome;
    /// Reported counters from an unfinished turn, excluding completed Usage events.
    /// Recovery may replay retained stdout and add these to completed observations.
    /// None means no recoverable pending counters; it never implies zero usage.
    fn pending_usage(&self) -> Option<Usage> {
        None
    }
    /// Checked by the supervisor after every stdout line. `Some(failure)` means
    /// "stop now": the supervisor kills the child group and settles failed with
    /// this failure (e.g. claude's init `apiKeySource` contradicts `require_billing`).
    fn abort(&mut self) -> Option<Failure> {
        None
    }
    /// Called after `finish`. Parsers whose success marker is not a
    /// `TurnCompleted` event (e.g. declarative harnesses) name what justified
    /// `Succeeded` here. The supervisor downgrades a `Succeeded` outcome to
    /// `protocol_error` when no `TurnCompleted` was emitted and this is `None`.
    fn terminal_evidence(&self) -> Option<String> {
        None
    }
}

/// The adapter's verdict for a run. The supervisor overrides `status` to
/// TimedOut/Cancelled when it killed the child itself.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub status: Status,
    pub final_text: Option<String>,
    pub structured_output: Option<serde_json::Value>,
    pub failure: Option<Failure>,
    pub native_session_id: Option<String>,
    pub served_model: Option<String>,
    /// Client-side configuration evidence; not proof of serving.
    pub selected_model: Option<String>,
    pub usage: Usage,
    pub billing_evidence: Option<String>,
    pub warnings: Vec<String>,
}

impl Outcome {
    pub fn failed(failure: Failure) -> Self {
        Outcome {
            status: Status::Failed,
            final_text: None,
            structured_output: None,
            failure: Some(failure),
            native_session_id: None,
            served_model: None,
            selected_model: None,
            usage: Usage::default(),
            billing_evidence: None,
            warnings: Vec::new(),
        }
    }
}

/// Reads a harness's native session store into normalized transcripts.
pub trait SessionReader: Send + Sync {
    /// Sessions newest-first.
    fn list(&self, filter: &SessionFilter) -> Result<Vec<SessionRef>, RhandError>;
    /// Find one session by native id (or unique id prefix).
    fn find(&self, native_session_id: &str) -> Result<Option<SessionRef>, RhandError> {
        let all = self.list(&SessionFilter::default())?;
        Ok(all
            .into_iter()
            .find(|s| s.native_session_id.starts_with(native_session_id)))
    }
    /// Parse a session file into events with per-line source accounting.
    fn read(&self, session: &SessionRef) -> Result<Transcript, RhandError>;
}

/// What kind of state a [`Locator`] points at (hosted mode, DESIGN §3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LocatorKind {
    Config,
    Data,
    Sessions,
    AuthFile,
}

/// One relocation variable: the path is `$var` joined with `under` (empty = the value itself).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnvPath {
    pub var: String,
    #[serde(default)]
    pub under: String,
}

/// One place a harness keeps config, data, sessions or a credential file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Locator {
    pub kind: LocatorKind,
    /// Relocation variables, in precedence order (first set one wins).
    #[serde(default)]
    pub env: Vec<EnvPath>,
    /// Default relative to `$HOME` (also the personal anchor).
    pub under_home: String,
    /// Levels to scan for symlinks; 0 = a file.
    pub depth: u8,
}

/// Which ancestor directories of the cwd the harness loads instruction files from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Ancestors {
    /// codex: walks from the git root down; claude: every ancestor.
    pub from_git_root: bool,
    /// Files loaded from an ancestor dir (globs relative to it), e.g. `.claude/**`.
    #[serde(default)]
    pub files: Vec<String>,
}

/// Where a harness keeps its state and login. Facts per adapter, verified against the
/// pinned binary (`fixtures/<h>/README.md`), like `billing_sensitive_env`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct HarnessHome {
    pub locators: Vec<Locator>,
    /// A non-empty value of any of these is an auth path without a stored login.
    pub auth_env: Vec<String>,
    /// Refuse before spawn when no auth path applies (hosted DESIGN §4).
    pub preflight: bool,
    /// `None` = no login command; `Some([])` = run the binary bare.
    pub login_args: Option<Vec<String>>,
    /// Exit 0 = logged in; empty = no status command.
    pub status_args: Vec<String>,
    /// `None` = ancestor behavior unverified.
    pub ancestors: Option<Ancestors>,
}

/// Native argv that makes a harness skip instruction files at given absolute globs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AncestorExclusion {
    pub prepend_args: Vec<String>,
    /// Flags whose presence in `extra_args` would undo `prepend_args`.
    pub conflicting_flags: Vec<String>,
}

/// Credential input shapes. The runtime reads these before persisting any run data.
#[derive(Debug, Clone, Default)]
pub struct SecretSources {
    /// Credential-bearing env inputs (URL variables contribute only embedded credentials).
    /// Names remain reportable.
    pub env: Vec<String>,
    /// Native TOML files containing header literals or env references.
    pub config_files: Vec<PathBuf>,
    /// Native flags accepting a TOML key=value override, separate or joined with `=`.
    pub config_args: Vec<String>,
}

/// Read-only native observations remain available even when preflight refuses launch.
#[derive(Debug, Clone, Default)]
pub struct PreflightReport {
    /// Classified from retained evidence, never from absence of a credential.
    pub billing: Option<Billing>,
    pub billing_evidence: Option<String>,
    pub failure: Option<Failure>,
}

/// Native stdin lifetime, independent of opt-in mailbox delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RunTransport {
    #[default]
    OneShot,
    Duplex,
}

/// One harness = live driver + optional historical reader + honest manifest.
pub trait Harness: Send + Sync {
    fn manifest(&self) -> HarnessManifest;

    /// Duplex adapters use `held_command` and `held_session` even without a mailbox.
    /// The default preserves existing adapters' one-shot run behavior.
    fn run_transport(&self) -> RunTransport {
        RunTransport::OneShot
    }

    /// Proven context control for this transport. Unknown/custom adapters default to none.
    fn context_enforcement(&self, _req: &RunRequest) -> Option<ContextEnforcement> {
        None
    }

    /// Whether read-only commands reliably exclude user MCP (or execute no tools).
    /// Declarative and unknown harnesses must opt in only after native verification.
    fn isolates_mcp(&self) -> bool {
        false
    }

    fn id(&self) -> String {
        self.manifest().id
    }

    /// Pure translation of a resolved request into a native command. Return
    /// `RhandError::Unsupported` (never silently drop) when the request asks for
    /// something this harness cannot do (e.g. output_schema, effort, persona).
    fn command(&self, req: &RunRequest, ctx: &LaunchContext) -> Result<CommandSpec, RhandError>;

    /// Declare credential-bearing native configuration; never redact in the adapter.
    fn secret_sources(&self, _req: &RunRequest) -> SecretSources {
        SecretSources::default()
    }

    /// Validate caller arguments before admission or command translation uses them.
    fn validate_extra_args(&self, _perms: Perms, _extra_args: &[String]) -> Result<(), Failure> {
        Ok(())
    }

    /// Validate launch prerequisites after hosted checks and before any native process is spawned.
    /// May read retained state; must not spawn or modify it. A failure is persisted unchanged.
    fn preflight(&self, _req: &RunRequest) -> Result<(), Failure> {
        Ok(())
    }

    /// Same read-only boundary as `preflight`, with observations retained on refusal.
    /// The default preserves existing adapters' validation behavior.
    fn preflight_report(&self, req: &RunRequest) -> PreflightReport {
        PreflightReport {
            failure: self.preflight(req).err(),
            ..Default::default()
        }
    }

    /// Optional active local check, shared by describe and launch. None means unverified.
    fn sandbox_probe(
        &self,
        _req: &RunRequest,
        _ctx: &LaunchContext,
    ) -> Result<Option<SandboxProbe>, RhandError> {
        Ok(None)
    }

    /// A fresh parser for one run.
    fn parser(&self, req: &RunRequest) -> Box<dyn StreamParser>;

    /// Map this harness's native billing evidence (`Outcome::billing_evidence`)
    /// to who pays, given the NAMES of the env keys the child ran with. Return
    /// `None` unless the evidence proves it: absence of an API key is never
    /// proof of a subscription on its own.
    fn billing_from_evidence(
        &self,
        _evidence: &str,
        _child_env_keys: &[String],
    ) -> Option<Billing> {
        None
    }

    /// Historical session reader, if this harness keeps sessions on disk.
    fn sessions(&self) -> Option<Box<dyn SessionReader>> {
        None
    }

    /// Hosted-mode facts: where this harness keeps state and login. `None` = no locators
    /// known (the run can then never be labelled isolated).
    fn home(&self) -> Option<HarnessHome> {
        None
    }

    /// Native argv that makes the harness skip instruction files at these absolute globs, and
    /// the flags whose presence in `extra_args` would undo it. `None` = no native exclusion.
    fn ancestor_exclusion(&self, _globs: &[String]) -> Option<AncestorExclusion> {
        None
    }

    /// Put hosted `AncestorExclusion::prepend_args` into this harness's own argv. Default:
    /// insert them before it. Override when a prepended flag is single-valued natively and
    /// `command()` already sets it (claude: a second `--settings` replaces the first).
    fn apply_prepend(
        &self,
        args: &mut Vec<String>,
        prepend: Vec<String>,
    ) -> Result<(), RhandError> {
        args.splice(0..0, prepend);
        Ok(())
    }

    /// Mailbox: what this harness's held (stdin-kept-open) channel supports. `None` = no
    /// held channel. Lives here, not in `Capabilities`, which is built by full literal.
    fn held_caps(&self) -> Option<HeldCaps> {
        None
    }

    /// Held transport stage 1: pure native command; reads no files. Used by mailbox
    /// runs or an adapter selecting `RunTransport::Duplex`.
    fn held_command(
        &self,
        _req: &RunRequest,
        _ctx: &LaunchContext,
    ) -> Result<CommandSpec, RhandError> {
        Err(RhandError::Unsupported(format!(
            "harness '{}' has no held-session (mailbox) channel",
            self.id()
        )))
    }

    /// Held transport stage 2: the session factory. Called only after `child_env` and
    /// `host::check_run`, so billing readers run after the hosted checks.
    fn held_session(
        &self,
        _req: &RunRequest,
        _ctx: &LaunchContext,
    ) -> Result<Box<dyn HeldSession>, RhandError> {
        Err(RhandError::Unsupported(format!(
            "harness '{}' has no held-session (mailbox) channel",
            self.id()
        )))
    }

    /// Mailbox recovery: pure scan of one native line. `WireDir::In` decodes an intent line
    /// from `stdin.native` into `Attempted`; `Out` decodes native receipts.
    fn held_receipts(&self, _dir: WireDir, _line: &str) -> Vec<Receipt> {
        Vec::new()
    }

    /// Recovery decoder for a terminal disposition on a single scrubbed stdout line.
    /// The mailbox correlates it to a recorded input intent using `native_ref`.
    fn held_terminal_receipt(&self, _line: &str) -> Option<TerminalReceipt> {
        None
    }
}
