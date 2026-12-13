//! Declarative harness: `[harnesses.<id>]` in config becomes a Harness without
//! writing Rust. See docs/adapters/generic.md.
//!
//! Honesty limits (by design): a declarative harness has no streaming parser,
//! so it emits no per-line events; the whole answer lands in `Outcome.final_text`
//! from `finish`. Success semantics are explicit in the spec (`success = ...`):
//! `"exit_code"` accepts exit status 0 as terminal evidence (opt-in, always
//! surfaced as a warning and via `terminal_evidence()`); `"json_pointer"`
//! requires a declared pointer to match a value on some stdout line. A text
//! harness that declares neither is rejected at `from_spec` time.

use rhand_core::*;
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
enum PromptMode {
    #[default]
    Stdin,
    Arg,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
enum PersonaMode {
    #[default]
    Unsupported,
    Prefix,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
enum OutputMode {
    #[default]
    Text,
    Json,
    Jsonl,
}

/// How a declarative harness proves a run succeeded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SuccessMode {
    /// Exit status 0 is accepted as terminal evidence. Opt-in by name.
    ExitCode,
    /// `success_pointer` (optionally `== success_equals`) must match on some stdout line.
    JsonPointer,
}

/// The `[harnesses.<id>]` table. Unknown keys are rejected so typos fail loud.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct GenericSpec {
    pub display_name: Option<String>,
    pub bin: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    prompt: PromptMode,
    pub model_args: Option<Vec<String>>,
    #[serde(default)]
    pub efforts: Vec<String>,
    pub effort_args: Option<Vec<String>>,
    /// Keys: read-only, workspace-write, yolo.
    #[serde(default)]
    pub perms: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    persona: PersonaMode,
    #[serde(default)]
    output: OutputMode,
    pub text_pointer: Option<String>,
    /// Required for `output = "text"`. See [`SuccessMode`].
    success: Option<SuccessMode>,
    /// With `success = "json_pointer"`: pointer that must match on some line (e.g. "/type").
    pub success_pointer: Option<String>,
    /// With `success = "json_pointer"`: value the pointer must equal (e.g. "result").
    /// Omitted = the pointer must exist and be neither null nor false.
    pub success_equals: Option<Value>,
    /// With `success = "json_pointer"`: pointer on the matched line; `true` there means the
    /// harness reported an error (e.g. "/is_error") and the run is `failed`.
    pub error_pointer: Option<String>,
    pub session_id_pointer: Option<String>,
    pub model_pointer: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub billing_sensitive_env: Vec<String>,
    #[serde(default)]
    pub version_args: Vec<String>,
    /// Hosted-mode locators and login facts (no ancestor-exclusion support). Absent = none
    /// declared, so a hosted run is labelled `unverified`.
    pub home: Option<HarnessHome>,
    /// Held-session (mailbox) transport. Absent = `--mailbox` is refused for this harness.
    pub mailbox: Option<MailboxSpec>,
}

/// `[harnesses.<id>.mailbox]`: a declared held transport (DESIGN §2.2, §2.3, §10.1).
/// rhand sends the prompt and each message as one JSONL frame on stdin
/// (`{"type":"user","id":<id>,"text":<text>}`); the child's own stdout lines are the only
/// evidence of consumption and of idleness. Requires `output = "jsonl"` and `prompt = "stdin"`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MailboxSpec {
    /// Pointer to the frame id in a stdout line. A line whose value there is a string is the
    /// child's receipt that it consumed that frame (`consumed`).
    pub receipt_pointer: String,
    /// Pointer that marks an idle line. With `idle_equals`, the value must equal it; without,
    /// the value must merely be present and neither null nor false.
    pub idle_pointer: String,
    pub idle_equals: Option<Value>,
    /// The child accepts a frame mid-turn. Default false: `--steer` is then refused.
    #[serde(default)]
    pub steer: bool,
}

pub struct Generic {
    id: String,
    spec: GenericSpec,
}

fn cfg(id: &str, msg: impl std::fmt::Display) -> RhandError {
    RhandError::Config(format!("[harnesses.{id}]: {msg}"))
}

impl Generic {
    /// Build a harness from its `[harnesses.<id>]` TOML table (as JSON Value).
    pub fn from_spec(id: &str, spec: &Value) -> Result<Generic, RhandError> {
        let spec: GenericSpec = serde_json::from_value(spec.clone())
            .map_err(|e| cfg(id, format!("{e} (see docs/adapters/generic.md)")))?;
        if spec.bin.trim().is_empty() {
            return Err(cfg(id, "`bin` must be a non-empty executable name or path"));
        }
        for k in spec.perms.keys() {
            if !matches!(k.as_str(), "read-only" | "workspace-write" | "yolo") {
                return Err(cfg(
                    id,
                    format!("unknown perms key '{k}' (allowed: read-only, workspace-write, yolo)"),
                ));
            }
        }
        match spec.success {
            None if spec.output == OutputMode::Text => {
                return Err(cfg(
                    id,
                    "output = \"text\" has no way to prove success; declare success = \"exit_code\" to accept exit status as terminal evidence (it is reported as such in every outcome), or use output = \"json\"/\"jsonl\" with success = \"json_pointer\"",
                ));
            }
            Some(SuccessMode::JsonPointer) => {
                if spec.output == OutputMode::Text {
                    return Err(cfg(id, "success = \"json_pointer\" needs output = \"json\" or \"jsonl\" (text stdout has no pointers); use success = \"exit_code\" for text"));
                }
                if spec.success_pointer.is_none() {
                    return Err(cfg(id, "success = \"json_pointer\" requires `success_pointer` (e.g. success_pointer = \"/type\", success_equals = \"result\")"));
                }
            }
            _ => {}
        }
        if spec.success != Some(SuccessMode::JsonPointer)
            && (spec.success_pointer.is_some()
                || spec.success_equals.is_some()
                || spec.error_pointer.is_some())
        {
            return Err(cfg(id, "`success_pointer`/`success_equals`/`error_pointer` only apply with success = \"json_pointer\""));
        }
        if spec.output != OutputMode::Text && spec.text_pointer.is_none() {
            return Err(cfg(id, "output = \"json\"/\"jsonl\" requires `text_pointer` (a JSON pointer such as \"/result\")"));
        }
        // Ancestor behavior is a fact rhand verifies per built-in adapter against the pinned
        // binary; a declaration cannot vouch for itself (hosted `rhand_isolation`, DESIGN §3.8).
        if spec.home.as_ref().is_some_and(|h| h.ancestors.is_some()) {
            return Err(cfg(
                id,
                "`home.ancestors` cannot be declared: rhand verifies ancestor-instruction behavior per built-in adapter, so a declared harness always runs hosted as `unverified`. Remove `ancestors` from the [home] table",
            ));
        }
        if let Some(m) = &spec.mailbox {
            for (k, p) in [
                ("receipt_pointer", &m.receipt_pointer),
                ("idle_pointer", &m.idle_pointer),
            ] {
                if !p.starts_with('/') {
                    return Err(cfg(
                        id,
                        format!("mailbox.{k} must be a JSON pointer starting with '/' (got '{p}')"),
                    ));
                }
            }
            if m.receipt_pointer == m.idle_pointer {
                return Err(cfg(id, "mailbox.receipt_pointer and mailbox.idle_pointer must differ: a receipt line must not double as an idle marker"));
            }
            if spec.output != OutputMode::Jsonl {
                return Err(cfg(id, "a [mailbox] table needs output = \"jsonl\" (receipts and idle markers are read from JSON stdout lines)"));
            }
            if spec.prompt != PromptMode::Stdin {
                return Err(cfg(id, "a [mailbox] table needs prompt = \"stdin\" (the prompt is the first JSONL frame)"));
            }
        }
        let has_placeholder = spec.args.iter().any(|a| a.contains("{prompt}"));
        if spec.prompt == PromptMode::Stdin && has_placeholder {
            return Err(cfg(
                id,
                "`{prompt}` appears in args but prompt = \"stdin\"; set prompt = \"arg\"",
            ));
        }
        Ok(Generic {
            id: id.to_string(),
            spec,
        })
    }

    fn binary_env(&self) -> String {
        let id: String = self
            .id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_uppercase()
                } else {
                    '_'
                }
            })
            .collect();
        format!("RHAND_{id}_BIN")
    }
}

impl Generic {
    fn require_mailbox(&self) -> Result<&MailboxSpec, RhandError> {
        self.spec.mailbox.as_ref().ok_or_else(|| {
            RhandError::Unsupported(format!(
                "harness '{}' declares no [harnesses.{0}.mailbox] table, so --mailbox is unsupported for it (see docs/adapters/generic.md)",
                self.id
            ))
        })
    }

    /// The prompt as `command` would send it (persona prefix included).
    fn effective_prompt(&self, req: &RunRequest) -> Result<String, RhandError> {
        match &req.persona {
            None => Ok(req.prompt.clone()),
            Some(p) if self.spec.persona == PersonaMode::Prefix => Ok(format!(
                "<system>\n{}\n</system>\n\n{}",
                p.system_prompt, req.prompt
            )),
            Some(p) => Err(RhandError::Unsupported(format!(
                "harness '{}': persona '{}' requested but this harness has persona = \"unsupported\"",
                self.id, p.name
            ))),
        }
    }
}

/// Frame id of the prompt. It is consumed like any frame but never reported as a receipt.
const PROMPT_FRAME_ID: &str = "prompt";

fn frame(id: &str, text: &str) -> String {
    serde_json::json!({"type": "user", "id": id, "text": text}).to_string()
}

/// Held session over a declared transport. Pure: it only reads the lines it is given.
///
/// Idle is a property of one new idle line, never accumulated (DESIGN §2.3): an idle line
/// proves idle only if every frame written so far was already consumed (its receipt line was
/// seen) before it. Any later write, receipt or text line invalidates the proof; only a newer
/// idle line can prove it again.
struct DeclaredHeld {
    mailbox: MailboxSpec,
    spec: GenericSpec,
    prompt: String,
    phase: Phase,
    /// Frame ids written but whose receipt line has not been seen.
    unconsumed: Vec<String>,
    /// Text seen since the last proof; becomes `final_text` at the next proof.
    pending_text: Option<String>,
    /// The answer of the turn the current proof closed. Cleared whenever work advances past
    /// that proof, so `finish` can never hand back an earlier turn's answer (MBS-M1).
    final_text: Option<String>,
    proofs: u32,
    /// A turn-advance signal followed the last proof (or there has been no proof).
    advanced_since_proof: bool,
    evidence: Option<String>,
    stdout_lines: u64,
    warned_unparseable: bool,
}

impl DeclaredHeld {
    fn new(mailbox: MailboxSpec, spec: GenericSpec, prompt: String) -> Self {
        DeclaredHeld {
            mailbox,
            spec,
            prompt,
            phase: Phase::Opening,
            unconsumed: Vec::new(),
            pending_text: None,
            final_text: None,
            proofs: 0,
            advanced_since_proof: true,
            evidence: None,
            stdout_lines: 0,
            warned_unparseable: false,
        }
    }

    fn is_idle_line(&self, v: &Value) -> bool {
        let Some(found) = v.pointer(&self.mailbox.idle_pointer) else {
            return false;
        };
        match &self.mailbox.idle_equals {
            Some(want) => found == want,
            None => !matches!(found, Value::Null | Value::Bool(false)),
        }
    }

    fn advance(&mut self) {
        if self.phase == Phase::Idle {
            self.phase = Phase::InTurn;
        }
        self.advanced_since_proof = true;
        self.final_text = None;
    }

    fn write(&mut self, id: &str, text: &str) -> Step {
        self.unconsumed.push(id.to_string());
        self.phase = Phase::InTurn;
        self.advanced_since_proof = true;
        self.final_text = None;
        Step {
            writes: vec![frame(id, text)],
            ..Step::default()
        }
    }
}

impl HeldSession for DeclaredHeld {
    fn open(&mut self) -> Step {
        let p = self.prompt.clone();
        self.write(PROMPT_FRAME_ID, &p)
    }

    fn on_stdout(&mut self, line: &str) -> Step {
        let mut step = Step::default();
        self.stdout_lines += 1;
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            if !self.warned_unparseable {
                self.warned_unparseable = true;
                step.events.push(EventKind::Notice {
                    text: format!(
                        "declared mailbox: unparseable stdout.native:{}; expected one JSON object per stdout line, with the stdin frame id echoed as a string at '{}'. Ignored output is not receipt or idle evidence; fix the harness output (see `rhand list harnesses --template`)",
                        self.stdout_lines, self.mailbox.receipt_pointer
                    ),
                });
            }
            return step;
        };
        if self.phase == Phase::Closed {
            return step;
        }
        if let Some(id) = v
            .pointer(&self.mailbox.receipt_pointer)
            .and_then(Value::as_str)
        {
            if let Some(i) = self.unconsumed.iter().position(|u| u == id) {
                self.unconsumed.remove(i);
                self.advance();
                if id != PROMPT_FRAME_ID {
                    step.receipts.push(Receipt {
                        id: id.to_string(),
                        kind: ReceiptKind::Consumed,
                        native_ref: None,
                        detail: "declared receipt line".into(),
                    });
                }
            }
        }
        if let Some(t) = self
            .spec
            .text_pointer
            .as_deref()
            .and_then(|p| v.pointer(p))
            .and_then(value_text)
        {
            self.advance();
            self.pending_text = Some(t.clone());
            step.events.push(EventKind::AssistantText { text: t });
        }
        if self.is_idle_line(&v) && self.unconsumed.is_empty() {
            self.phase = Phase::Idle;
            self.advanced_since_proof = false;
            self.proofs += 1;
            self.final_text = self.pending_text.take();
            self.evidence = Some(format!(
                "declared idle marker {} (proof {}), every written frame consumed before it",
                self.mailbox.idle_pointer, self.proofs
            ));
            step.events.push(EventKind::TurnCompleted {});
        }
        step
    }

    fn deliver(&mut self, d: &Delivery) -> Result<Step, RhandError> {
        if self.phase == Phase::Closed {
            return Err(RhandError::Unsupported(
                "declared held session is closed; no further frames can be written".into(),
            ));
        }
        match d.mode {
            DeliveryMode::Restart => Err(RhandError::Unsupported(
                "a declared mailbox harness cannot restart a turn".into(),
            )),
            DeliveryMode::Steer if !self.mailbox.steer => Err(RhandError::Unsupported(
                "this declared harness has steer = false in its [mailbox] table; use queue".into(),
            )),
            _ => Ok(self.write(&d.id, &d.text)),
        }
    }

    fn close(&mut self) -> Step {
        self.phase = Phase::Closed;
        Step {
            close_input: true,
            ..Step::default()
        }
    }

    fn phase(&self) -> Phase {
        self.phase
    }

    fn finish(&mut self, exit: &ExitInfo) -> Outcome {
        let tail = exit.stderr_tail.trim();
        if exit.code != Some(0) {
            let how = match (exit.code, exit.signal) {
                (Some(c), _) => format!("exited with status {c}"),
                (None, Some(sig)) => format!("killed by signal {sig}"),
                _ => "ended without an exit status".to_string(),
            };
            let mut o = Outcome::failed(Failure::new(
                FailureClass::HarnessCrash,
                format!(
                    "harness {how}; stderr_tail: {}",
                    if tail.is_empty() { "<empty>" } else { tail }
                ),
                "exit",
            ));
            o.final_text = self.final_text.clone();
            return o;
        }
        if self.proofs == 0 || self.advanced_since_proof {
            return Outcome::failed(Failure::new(
                FailureClass::ProtocolError,
                format!(
                    "turn was in flight when the harness exited: the last idle proof ({} so far) was followed by a write, receipt or output, or there was none; unconsumed frames: {:?}",
                    self.proofs, self.unconsumed
                ),
                "adapter",
            ));
        }
        Outcome {
            status: Status::Succeeded,
            final_text: self.final_text.clone(),
            structured_output: None,
            failure: None,
            native_session_id: None,
            served_model: None,
            selected_model: None,
            usage: Usage::default(),
            billing_evidence: None,
            warnings: vec!["terminal evidence: declared idle marker only (declarative mailbox harness; no native success marker)".into()],
        }
    }

    fn terminal_evidence(&self) -> Option<String> {
        self.evidence.clone()
    }
}

fn subst(tpl: &[String], key: &str, val: &str) -> Vec<String> {
    tpl.iter().map(|a| a.replace(key, val)).collect()
}

fn support(present: bool) -> Support {
    if present {
        Support::Unverified
    } else {
        Support::Unsupported
    }
}

impl Harness for Generic {
    fn manifest(&self) -> HarnessManifest {
        let s = &self.spec;
        let p = |k: &str| support(s.perms.contains_key(k));
        HarnessManifest {
            id: self.id.clone(),
            display_name: s.display_name.clone().unwrap_or_else(|| self.id.clone()),
            default_binary: s.bin.clone(),
            binary_env: self.binary_env(),
            efforts: s.efforts.clone(),
            billing_sensitive_env: s.billing_sensitive_env.clone(),
            capabilities: Capabilities {
                streaming_events: Support::Unsupported,
                resume: Support::Unsupported,
                output_schema: Support::Unsupported,
                persona: support(s.persona == PersonaMode::Prefix),
                effort: support(s.effort_args.is_some() && !s.efforts.is_empty()),
                perms_read_only: p("read-only"),
                perms_workspace_write: p("workspace-write"),
                perms_yolo: p("yolo"),
                usage: Support::Unsupported,
                served_model: support(s.model_pointer.is_some() && s.output != OutputMode::Text),
                billing_evidence: Support::Unsupported,
                session_reader: Support::Unsupported,
            },
            version_args: s.version_args.clone(),
        }
    }

    fn home(&self) -> Option<HarnessHome> {
        self.spec.home.clone()
    }

    fn command(&self, req: &RunRequest, ctx: &LaunchContext) -> Result<CommandSpec, RhandError> {
        let s = &self.spec;
        let id = &self.id;
        let un = |m: String| RhandError::Unsupported(format!("harness '{id}': {m}"));

        if req.allow_web {
            return Err(un(
                "--allow-web is not supported by declarative harnesses; drop --allow-web, pass native flags after `--` (or in `args`), or use -H claude / -H codex".into(),
            ));
        }
        if req.output_schema.is_some() {
            return Err(un(
                "output_schema is not supported by declarative harnesses; drop --output-schema"
                    .into(),
            ));
        }
        if req.resume.is_some() {
            return Err(un(
                "resume is not supported by declarative harnesses; drop --resume".into(),
            ));
        }

        let mut prompt = req.prompt.clone();
        if let Some(persona) = &req.persona {
            match s.persona {
                PersonaMode::Prefix => {
                    prompt = format!(
                        "<system>\n{}\n</system>\n\n{}",
                        persona.system_prompt, prompt
                    );
                }
                PersonaMode::Unsupported => {
                    return Err(un(format!(
                        "persona '{}' requested but this harness has persona = \"unsupported\"; set persona = \"prefix\" in its table to prepend it to the prompt, or drop the persona",
                        persona.name
                    )));
                }
            }
        }

        let mut args = s.args.clone();
        if s.prompt == PromptMode::Arg {
            for a in args.iter_mut() {
                if a.contains("{prompt}") {
                    *a = a.replace("{prompt}", &prompt);
                }
            }
        }

        if let Some(model) = &req.model {
            let tpl = s.model_args.as_ref().ok_or_else(|| {
                un(format!("model '{model}' requested but no `model_args` declared (e.g. model_args = [\"--model\", \"{{model}}\"])"))
            })?;
            args.extend(subst(tpl, "{model}", model));
        }

        if let Some(effort) = &req.effort {
            let tpl = s.effort_args.as_ref().ok_or_else(|| {
                un(format!("effort '{effort}' requested but no `effort_args` declared (e.g. effort_args = [\"--effort\", \"{{effort}}\"])"))
            })?;
            if !s.efforts.is_empty() && !s.efforts.contains(effort) {
                return Err(un(format!(
                    "effort '{effort}' not in declared efforts {:?}",
                    s.efforts
                )));
            }
            args.extend(subst(tpl, "{effort}", effort));
        }

        let posture = match req.perms {
            Perms::Native => None,
            Perms::ReadOnly => Some("read-only"),
            Perms::WorkspaceWrite => Some("workspace-write"),
            Perms::Yolo => Some("yolo"),
        };
        if let Some(key) = posture {
            let flags = s.perms.get(key).ok_or_else(|| {
                un(format!("perms '{key}' requested but the `perms` table has no '{key}' entry; declared: {:?}", s.perms.keys().collect::<Vec<_>>()))
            })?;
            args.extend(flags.iter().cloned());
        }

        args.extend(req.extra_args.iter().cloned());

        let stdin = match s.prompt {
            PromptMode::Stdin => Some(prompt),
            PromptMode::Arg => {
                if !s.args.iter().any(|a| a.contains("{prompt}")) {
                    args.push(prompt);
                }
                None
            }
        };

        Ok(CommandSpec {
            program: ctx.binary.clone(),
            args,
            stdin,
            env_set: s.env.clone(),
            env_unset: session_env::unset(),
            cwd: req.cwd.clone(),
            files: Vec::new(),
        })
    }

    fn held_caps(&self) -> Option<HeldCaps> {
        self.spec.mailbox.as_ref().map(|m| HeldCaps {
            steer: if m.steer {
                Support::Supported
            } else {
                Support::Unsupported
            },
            restart: Support::Unsupported,
        })
    }

    /// Pure: the same argv as `command`, with no stdin (the prompt is the first frame).
    fn held_command(
        &self,
        req: &RunRequest,
        ctx: &LaunchContext,
    ) -> Result<CommandSpec, RhandError> {
        self.require_mailbox()?;
        let mut c = self.command(req, ctx)?;
        c.stdin = None;
        Ok(c)
    }

    fn held_session(
        &self,
        req: &RunRequest,
        _ctx: &LaunchContext,
    ) -> Result<Box<dyn HeldSession>, RhandError> {
        let mailbox = self.require_mailbox()?.clone();
        let prompt = self.effective_prompt(req)?;
        Ok(Box::new(DeclaredHeld::new(
            mailbox,
            self.spec.clone(),
            prompt,
        )))
    }

    fn held_receipts(&self, dir: WireDir, line: &str) -> Vec<Receipt> {
        let Some(m) = &self.spec.mailbox else {
            return Vec::new();
        };
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return Vec::new();
        };
        let (ptr, kind) = match dir {
            WireDir::In => ("/id", ReceiptKind::Attempted),
            WireDir::Out => (m.receipt_pointer.as_str(), ReceiptKind::Consumed),
        };
        // An intent line is only ever rhand's own frame; guard on its type so a stray
        // line in `stdin.native` is not read as an attempt.
        if dir == WireDir::In && v.pointer("/type").and_then(Value::as_str) != Some("user") {
            return Vec::new();
        }
        match v.pointer(ptr).and_then(Value::as_str) {
            Some(id) if id != PROMPT_FRAME_ID => vec![Receipt {
                id: id.to_string(),
                kind,
                native_ref: None,
                detail: String::new(),
            }],
            _ => Vec::new(),
        }
    }

    fn parser(&self, _req: &RunRequest) -> Box<dyn StreamParser> {
        Box::new(GenericParser {
            spec: self.spec.clone(),
            lines: Vec::new(),
            evidence: None,
        })
    }
}

struct GenericParser {
    spec: GenericSpec,
    lines: Vec<String>,
    /// What justified `Succeeded`; set only by a successful `finish`.
    evidence: Option<String>,
}

impl StreamParser for GenericParser {
    /// Lines are buffered; nothing is emitted live (declarative harnesses do not stream).
    fn on_stdout(&mut self, line: &str) -> Vec<EventKind> {
        self.lines.push(line.to_string());
        Vec::new()
    }

    fn finish(&mut self, exit: &ExitInfo) -> Outcome {
        self.evidence = None;
        let s = &self.spec;
        let tail = exit.stderr_tail.trim();
        if exit.code != Some(0) {
            let how = match (exit.code, exit.signal) {
                (Some(c), _) => format!("exited with status {c}"),
                (None, Some(sig)) => format!("killed by signal {sig}"),
                _ => "ended without an exit status".to_string(),
            };
            let mut o = Outcome::failed(Failure::new(
                FailureClass::HarnessCrash,
                format!(
                    "harness {how}; stderr_tail: {}",
                    if tail.is_empty() { "<empty>" } else { tail }
                ),
                "exit",
            ));
            // Keep any text we did get; it is evidence, not success.
            o.final_text = Some(self.lines.join("\n")).filter(|t| !t.trim().is_empty());
            return o;
        }
        let proto = |msg: String| {
            Outcome::failed(Failure::new(FailureClass::ProtocolError, msg, "adapter"))
        };
        let ptr = s.text_pointer.as_deref().unwrap_or("");
        let exit_code_evidence = || "exit status 0 (declared success = exit_code)".to_string();
        let exit_code_warning = || {
            "terminal evidence: exit status only (declared success = exit_code; the harness has no native success marker)"
                .to_string()
        };

        let (text, session, model, warnings, evidence) = match s.output {
            OutputMode::Text => {
                let t = self.lines.join("\n");
                if t.trim().is_empty() {
                    return proto("exit 0 but stdout was empty; a text harness with no output is not evidence of an answer".into());
                }
                (
                    t,
                    None,
                    None,
                    vec![exit_code_warning()],
                    exit_code_evidence(),
                )
            }
            OutputMode::Json => {
                let raw = self.lines.join("\n");
                let v: Value = match serde_json::from_str(raw.trim()) {
                    Ok(v) => v,
                    Err(e) => {
                        return proto(format!("stdout is not valid JSON (output = \"json\"): {e}"))
                    }
                };
                let Some(t) = v.pointer(ptr).and_then(value_text) else {
                    return proto(format!(
                        "JSON has no text at pointer '{ptr}' (output = \"json\")"
                    ));
                };
                let (warning, evidence) = match s.success {
                    Some(SuccessMode::JsonPointer) => {
                        if !pointer_matches(&v, s) {
                            return proto(format!(
                                "exit 0 but {} did not match in the JSON document",
                                describe_success(s)
                            ));
                        }
                        if error_flagged(&v, s) {
                            return harness_error(s, &t);
                        }
                        (
                            None,
                            format!("{} matched the JSON document", describe_success(s)),
                        )
                    }
                    Some(SuccessMode::ExitCode) => {
                        (Some(exit_code_warning()), exit_code_evidence())
                    }
                    None => (
                        Some(json_warning(ptr)),
                        format!(
                            "exit status 0 + text found at '{ptr}' (no success marker declared)"
                        ),
                    ),
                };
                (
                    t,
                    ptr_text(&v, &s.session_id_pointer),
                    ptr_text(&v, &s.model_pointer),
                    warning.into_iter().collect(),
                    evidence,
                )
            }
            OutputMode::Jsonl => {
                let (mut text, mut session, mut model) = (None, None, None);
                let mut matched: Option<usize> = None;
                let mut flagged: Option<Value> = None;
                let mut bad = 0usize;
                let mut marker_evidence: Option<String> = None;
                for (i, l) in self
                    .lines
                    .iter()
                    .enumerate()
                    .filter(|(_, l)| !l.trim().is_empty())
                {
                    match serde_json::from_str::<Value>(l) {
                        Ok(v) => {
                            if let Some(t) = v.pointer(ptr).and_then(value_text) {
                                text = Some(t);
                            }
                            session = ptr_text(&v, &s.session_id_pointer).or(session);
                            model = ptr_text(&v, &s.model_pointer).or(model);
                            if s.success == Some(SuccessMode::JsonPointer) && pointer_matches(&v, s)
                            {
                                matched = Some(i);
                                flagged = error_flagged(&v, s).then_some(v);
                            }
                        }
                        Err(_) => bad += 1,
                    }
                }
                if s.success == Some(SuccessMode::JsonPointer) {
                    let Some(i) = matched else {
                        return proto(format!(
                            "exit 0 but no stdout line matched {} ({} line(s), {bad} unparseable); without a matching line the run has no terminal evidence",
                            describe_success(s),
                            self.lines.len()
                        ));
                    };
                    if flagged.is_some() {
                        return harness_error(s, text.as_deref().unwrap_or(""));
                    }
                    marker_evidence = Some(format!(
                        "{} matched stdout line {i} (0-based)",
                        describe_success(s)
                    ));
                }
                let Some(t) = text else {
                    return proto(format!(
                        "no line had text at pointer '{ptr}' (output = \"jsonl\"; {bad} unparseable line(s) of {})",
                        self.lines.len()
                    ));
                };
                let mut w = Vec::new();
                let evidence = match (marker_evidence, s.success) {
                    (Some(e), _) => e,
                    (None, Some(SuccessMode::ExitCode)) => {
                        w.push(exit_code_warning());
                        exit_code_evidence()
                    }
                    _ => {
                        w.push(json_warning(ptr));
                        format!(
                            "exit status 0 + text found at '{ptr}' (no success marker declared)"
                        )
                    }
                };
                if bad > 0 {
                    w.push(format!(
                        "{bad} stdout line(s) were not valid JSON and were ignored"
                    ));
                }
                (t, session, model, w, evidence)
            }
        };

        self.evidence = Some(evidence);
        Outcome {
            status: Status::Succeeded,
            final_text: Some(text),
            structured_output: None,
            failure: None,
            native_session_id: session,
            served_model: model,
            selected_model: None,
            usage: Usage::default(),
            billing_evidence: None,
            warnings,
        }
    }

    fn terminal_evidence(&self) -> Option<String> {
        self.evidence.clone()
    }
}

fn describe_success(s: &GenericSpec) -> String {
    let ptr = s.success_pointer.as_deref().unwrap_or("");
    match &s.success_equals {
        Some(v) => format!("success pointer {ptr} == {v}"),
        None => format!("success pointer {ptr} (present, non-null)"),
    }
}

fn pointer_matches(v: &Value, s: &GenericSpec) -> bool {
    let Some(found) = s.success_pointer.as_deref().and_then(|p| v.pointer(p)) else {
        return false;
    };
    match &s.success_equals {
        Some(want) => found == want,
        None => !matches!(found, Value::Null | Value::Bool(false)),
    }
}

fn error_flagged(v: &Value, s: &GenericSpec) -> bool {
    s.error_pointer.as_deref().and_then(|p| v.pointer(p)) == Some(&Value::Bool(true))
}

fn harness_error(s: &GenericSpec, text: &str) -> Outcome {
    let mut o = Outcome::failed(Failure::new(
        FailureClass::Unknown,
        format!(
            "harness reported an error at {} (error_pointer); its text: {}",
            s.error_pointer.as_deref().unwrap_or(""),
            if text.trim().is_empty() {
                "<none>"
            } else {
                text
            }
        ),
        "adapter",
    ));
    o.final_text = Some(text.to_string()).filter(|t| !t.trim().is_empty());
    o
}

fn json_warning(ptr: &str) -> String {
    format!("terminal evidence: exit 0 + text found at '{ptr}' (declarative harness; no native success marker)")
}

fn value_text(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

fn ptr_text(v: &Value, ptr: &Option<String>) -> Option<String> {
    ptr.as_deref()
        .and_then(|p| v.pointer(p))
        .and_then(value_text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn gen(toml_src: &str) -> Generic {
        let v: toml::Value = toml::from_str(toml_src).unwrap();
        let json = serde_json::to_value(v).unwrap();
        Generic::from_spec("my-cli", &json).unwrap()
    }
    fn ctx() -> LaunchContext {
        LaunchContext {
            binary: PathBuf::from("/bin/x"),
            run_dir: PathBuf::from("/tmp/r"),
        }
    }
    fn req(prompt: &str) -> RunRequest {
        RunRequest {
            prompt: prompt.into(),
            harness: "my-cli".into(),
            ..Default::default()
        }
    }
    fn exit(code: i32, stderr: &str) -> ExitInfo {
        ExitInfo {
            code: Some(code),
            stderr_tail: stderr.into(),
            ..Default::default()
        }
    }
    fn unsupported(r: Result<CommandSpec, RhandError>) -> String {
        match r {
            Err(RhandError::Unsupported(m)) => m,
            other => panic!("expected Unsupported, got {other:?}"),
        }
    }

    const FULL: &str = r#"
        bin = "mycli"
        success = "exit_code"
        args = ["run"]
        model_args = ["--model", "{model}"]
        efforts = ["low", "high"]
        effort_args = ["--effort", "{effort}"]
        env = { MYCLI_COLOR = "0" }
        [perms]
        read-only = ["--ro"]
        yolo = ["--yes"]
    "#;

    #[test]
    fn stdin_prompt_and_all_args() {
        let h = gen(FULL);
        let mut r = req("hello");
        r.model = Some("m1".into());
        r.effort = Some("high".into());
        r.perms = Perms::ReadOnly;
        r.extra_args = vec!["--x".into()];
        let c = h.command(&r, &ctx()).unwrap();
        assert_eq!(
            c.args,
            ["run", "--model", "m1", "--effort", "high", "--ro", "--x"]
        );
        assert_eq!(c.stdin.as_deref(), Some("hello"));
        assert_eq!(c.env_set.get("MYCLI_COLOR").map(String::as_str), Some("0"));
        assert_eq!(h.manifest().binary_env, "RHAND_MY_CLI_BIN");
    }

    #[test]
    fn arg_prompt_placeholder_and_append() {
        let h = gen(
            "bin='x'\nsuccess='exit_code'\nprompt='arg'\nargs=['run','-p','{prompt}','--quiet']",
        );
        let c = h.command(&req("hi there"), &ctx()).unwrap();
        assert_eq!(c.args, ["run", "-p", "hi there", "--quiet"]);
        assert!(c.stdin.is_none());
        let h = gen("bin='x'\nsuccess='exit_code'\nprompt='arg'\nargs=['run']");
        assert_eq!(h.command(&req("hi"), &ctx()).unwrap().args, ["run", "hi"]);
    }

    #[test]
    fn unsupported_requests_fail_loud() {
        let h = gen("bin='x'\nsuccess='exit_code'");
        let mut r = req("p");
        r.model = Some("m".into());
        assert!(unsupported(h.command(&r, &ctx())).contains("model_args"));
        let mut r = req("p");
        r.effort = Some("high".into());
        assert!(unsupported(h.command(&r, &ctx())).contains("effort_args"));
        let mut r = req("p");
        r.perms = Perms::Yolo;
        assert!(unsupported(h.command(&r, &ctx())).contains("yolo"));
        let mut r = req("p");
        r.output_schema = Some(serde_json::json!({}));
        assert!(unsupported(h.command(&r, &ctx())).contains("output_schema"));
        let mut r = req("p");
        r.resume = Some("s".into());
        assert!(unsupported(h.command(&r, &ctx())).contains("resume"));
        let mut r = req("p");
        r.persona = Some(Persona {
            name: "n".into(),
            system_prompt: "S".into(),
            source: None,
        });
        assert!(unsupported(h.command(&r, &ctx())).contains("persona"));
        // effort outside declared vocabulary
        let h = gen(FULL);
        let mut r = req("p");
        r.effort = Some("max".into());
        assert!(unsupported(h.command(&r, &ctx())).contains("declared efforts"));
        // perms not declared in an otherwise-capable table
        let mut r = req("p");
        r.perms = Perms::WorkspaceWrite;
        assert!(unsupported(h.command(&r, &ctx())).contains("workspace-write"));
    }

    #[test]
    fn persona_prefix() {
        let h = gen("bin='x'\nsuccess='exit_code'\npersona='prefix'");
        let mut r = req("do it");
        r.persona = Some(Persona {
            name: "n".into(),
            system_prompt: "Be terse.".into(),
            source: None,
        });
        assert_eq!(
            h.command(&r, &ctx()).unwrap().stdin.unwrap(),
            "<system>\nBe terse.\n</system>\n\ndo it"
        );
        assert_eq!(h.manifest().capabilities.persona, Support::Unverified);
    }

    #[test]
    fn spec_validation() {
        let bad = |t: &str| {
            let v = serde_json::to_value(toml::from_str::<toml::Value>(t).unwrap()).unwrap();
            Generic::from_spec("x", &v)
                .err()
                .expect("should fail")
                .to_string()
        };
        assert!(bad("args=[]").contains("bin"));
        assert!(bad("bin='x'\nbogus=1").contains("bogus"));
        // F3: a text harness must name how success is proven
        let e = bad("bin='x'");
        assert!(
            e.contains("success = \"exit_code\"") && e.contains("terminal evidence"),
            "{e}"
        );
        assert!(bad("bin='x'\nsuccess='json_pointer'\nsuccess_pointer='/t'").contains("json"));
        assert!(
            bad("bin='x'\noutput='jsonl'\ntext_pointer='/t'\nsuccess='json_pointer'")
                .contains("success_pointer")
        );
        assert!(bad("bin='x'\nsuccess='exit_code'\nsuccess_pointer='/t'").contains("only apply"));
        assert!(bad("bin='x'\nsuccess='nope'").contains("nope"));
        assert!(bad("bin='x'\noutput='json'").contains("text_pointer"));
        assert!(bad("bin='x'\n[perms]\nfoo=[]").contains("foo"));
        assert!(bad("bin='x'\nsuccess='exit_code'\nargs=['{prompt}']").contains("prompt = \"arg\""));
    }

    #[test]
    fn home_table_feeds_home_and_rejects_unknown_keys() {
        let g = gen("bin='x'\nsuccess='exit_code'");
        assert!(g.home().is_none(), "no table: no locators (unverified)");
        let g = gen(r#"
bin = 'x'
success = 'exit_code'
[home]
auth_env = ['X_API_KEY']
login_args = ['login']
status_args = ['status']
[[home.locators]]
kind = 'auth_file'
under_home = '.x/auth.json'
depth = 0
env = [{ var = 'X_HOME', under = 'auth.json' }]
"#);
        let h = g.home().expect("declared home");
        assert_eq!(h.auth_env, ["X_API_KEY"]);
        assert_eq!(h.login_args, Some(vec!["login".to_string()]));
        assert_eq!(h.status_args, ["status"]);
        assert!(!h.preflight && h.ancestors.is_none());
        assert_eq!(h.locators[0].kind, LocatorKind::AuthFile);
        assert_eq!(h.locators[0].env[0].under, "auth.json");
        assert!(g.ancestor_exclusion(&["/x".into()]).is_none());

        let bad = |t: &str| {
            let v = serde_json::to_value(toml::from_str::<toml::Value>(t).unwrap()).unwrap();
            Generic::from_spec("x", &v)
                .err()
                .expect("should fail")
                .to_string()
        };
        let base = "bin='x'\nsuccess='exit_code'\n";
        assert!(bad(&format!("{base}[home]\nbogus=1")).contains("bogus"));
        let nested =
            format!("{base}[[home.locators]]\nkind='config'\nunder_home='.x'\ndepth=1\nnope=1");
        assert!(bad(&nested).contains("nope"));
        // A declaration cannot manufacture verified ancestor facts (H2S-M2), even under a
        // built-in id it shadows.
        let anc = format!("{base}[home]\nancestors = {{ from_git_root = false, files = [] }}\n[[home.locators]]\nkind='config'\nunder_home='.x'\ndepth=1");
        assert!(bad(&anc).contains("`home.ancestors` cannot be declared"));
        let v = serde_json::to_value(toml::from_str::<toml::Value>(&anc).unwrap()).unwrap();
        assert!(Generic::from_spec("claude", &v).is_err());
    }

    #[test]
    fn capabilities_are_honest() {
        let c = gen(FULL).manifest().capabilities;
        assert_eq!(c.perms_read_only, Support::Unverified);
        assert_eq!(c.perms_workspace_write, Support::Unsupported);
        assert_eq!(c.effort, Support::Unverified);
        assert_eq!(c.resume, Support::Unsupported);
        assert_eq!(c.streaming_events, Support::Unsupported);
        assert_eq!(c.persona, Support::Unsupported);
    }

    #[test]
    fn text_outcome() {
        let h = gen("bin='x'\nsuccess='exit_code'");
        let mut p = h.parser(&req("p"));
        assert!(p.on_stdout("line one").is_empty());
        p.on_stdout("line two");
        let o = p.finish(&exit(0, ""));
        assert_eq!(o.status, Status::Succeeded);
        assert_eq!(o.final_text.as_deref(), Some("line one\nline two"));
        assert!(o
            .warnings
            .iter()
            .any(|w| w.contains("declared success = exit_code")));
        assert_eq!(
            p.terminal_evidence().as_deref(),
            Some("exit status 0 (declared success = exit_code)")
        );

        let mut p = h.parser(&req("p"));
        p.on_stdout("partial");
        let o = p.finish(&exit(3, "boom\n"));
        assert_eq!(o.status, Status::Failed);
        let f = o.failure.unwrap();
        assert_eq!(f.class, FailureClass::HarnessCrash);
        assert!(f.message.contains("status 3") && f.message.contains("boom"));

        let mut p = h.parser(&req("p"));
        let o = p.finish(&exit(0, ""));
        assert_eq!(o.failure.unwrap().class, FailureClass::ProtocolError);

        let mut p = h.parser(&req("p"));
        let o = p.finish(&ExitInfo {
            code: None,
            signal: Some(9),
            ..Default::default()
        });
        assert!(o.failure.unwrap().message.contains("signal 9"));
    }

    #[test]
    fn json_outcome() {
        let h = gen("bin='x'\noutput='json'\ntext_pointer='/result/text'\nsession_id_pointer='/sid'\nmodel_pointer='/model'");
        let mut p = h.parser(&req("p"));
        p.on_stdout("{\"sid\":\"s-1\",\"model\":\"m-x\",");
        p.on_stdout("\"result\":{\"text\":\"ans\"}}");
        let o = p.finish(&exit(0, ""));
        assert_eq!(o.status, Status::Succeeded);
        assert_eq!(o.final_text.as_deref(), Some("ans"));
        assert_eq!(o.native_session_id.as_deref(), Some("s-1"));
        assert_eq!(o.served_model.as_deref(), Some("m-x"));

        let mut p = h.parser(&req("p"));
        p.on_stdout("not json");
        assert_eq!(
            p.finish(&exit(0, "")).failure.unwrap().class,
            FailureClass::ProtocolError
        );

        let mut p = h.parser(&req("p"));
        p.on_stdout("{\"other\":1}");
        let f = p.finish(&exit(0, "")).failure.unwrap();
        assert_eq!(f.class, FailureClass::ProtocolError);
        assert!(f.message.contains("/result/text"));
    }

    #[test]
    fn jsonl_outcome() {
        let h = gen("bin='x'\noutput='jsonl'\ntext_pointer='/text'\nsession_id_pointer='/session'");
        let mut p = h.parser(&req("p"));
        p.on_stdout("{\"session\":\"s9\"}");
        p.on_stdout("{\"text\":\"first\"}");
        p.on_stdout("garbage");
        p.on_stdout("{\"text\":\"last\"}");
        let o = p.finish(&exit(0, ""));
        assert_eq!(o.status, Status::Succeeded);
        assert_eq!(o.final_text.as_deref(), Some("last"));
        assert_eq!(o.native_session_id.as_deref(), Some("s9"));
        assert!(o.warnings.iter().any(|w| w.contains("not valid JSON")));

        let mut p = h.parser(&req("p"));
        p.on_stdout("{\"x\":1}");
        assert_eq!(
            p.finish(&exit(0, "")).failure.unwrap().class,
            FailureClass::ProtocolError
        );
    }

    #[test]
    fn json_without_success_key_keeps_text_pointer_evidence() {
        let h = gen("bin='x'\noutput='json'\ntext_pointer='/r'");
        let mut p = h.parser(&req("p"));
        p.on_stdout("{\"r\":\"ans\"}");
        assert_eq!(p.finish(&exit(0, "")).status, Status::Succeeded);
        assert!(p
            .terminal_evidence()
            .unwrap()
            .contains("text found at '/r'"));
    }

    const STREAM: &str = "bin='x'\noutput='jsonl'\ntext_pointer='/result'\nsession_id_pointer='/session_id'\nsuccess='json_pointer'\nsuccess_pointer='/type'\nsuccess_equals='result'\nerror_pointer='/is_error'";

    #[test]
    fn json_pointer_success_names_the_matching_line() {
        let mut p = gen(STREAM).parser(&req("p"));
        p.on_stdout("{\"type\":\"system\",\"session_id\":\"s1\"}");
        p.on_stdout("not json");
        p.on_stdout("{\"type\":\"result\",\"is_error\":false,\"result\":\"done\"}");
        let o = p.finish(&exit(0, ""));
        assert_eq!(o.status, Status::Succeeded);
        assert_eq!(o.final_text.as_deref(), Some("done"));
        assert_eq!(o.native_session_id.as_deref(), Some("s1"));
        let ev = p.terminal_evidence().unwrap();
        assert!(
            ev.contains("/type") && ev.contains("\"result\"") && ev.contains("line 2"),
            "{ev}"
        );
    }

    #[test]
    fn json_pointer_without_matching_line_is_protocol_error_even_at_exit_0() {
        let mut p = gen(STREAM).parser(&req("p"));
        // has text at /result but never the declared success marker
        p.on_stdout("{\"type\":\"assistant\",\"result\":\"partial\"}");
        let o = p.finish(&exit(0, ""));
        assert_eq!(o.failure.unwrap().class, FailureClass::ProtocolError);
        assert!(p.terminal_evidence().is_none());
    }

    #[test]
    fn json_pointer_error_flag_fails_the_run() {
        let mut p = gen(STREAM).parser(&req("p"));
        p.on_stdout("{\"type\":\"result\",\"is_error\":true,\"result\":\"rate limited\"}");
        let o = p.finish(&exit(0, ""));
        assert_eq!(o.status, Status::Failed);
        assert!(o.failure.unwrap().message.contains("rate limited"));
        assert!(p.terminal_evidence().is_none());
    }

    #[test]
    fn json_pointer_on_single_json_document_and_nonzero_exit() {
        let h = gen("bin='x'\noutput='json'\ntext_pointer='/result'\nsuccess='json_pointer'\nsuccess_pointer='/subtype'\nsuccess_equals='success'");
        let mut p = h.parser(&req("p"));
        p.on_stdout("{\"subtype\":\"success\",\"result\":\"ok\"}");
        assert_eq!(p.finish(&exit(0, "")).status, Status::Succeeded);
        let mut p = h.parser(&req("p"));
        p.on_stdout("{\"subtype\":\"error\",\"result\":\"no\"}");
        assert_eq!(
            p.finish(&exit(0, "")).failure.unwrap().class,
            FailureClass::ProtocolError
        );
        // a matching marker never rescues a non-zero exit
        let mut p = h.parser(&req("p"));
        p.on_stdout("{\"subtype\":\"success\",\"result\":\"ok\"}");
        assert_eq!(
            p.finish(&exit(2, "x")).failure.unwrap().class,
            FailureClass::HarnessCrash
        );
        assert!(p.terminal_evidence().is_none());
    }

    #[test]
    fn success_pointer_without_equals_needs_a_present_non_null_value() {
        let h = gen("bin='x'\noutput='jsonl'\ntext_pointer='/t'\nsuccess='json_pointer'\nsuccess_pointer='/done'");
        let mut p = h.parser(&req("p"));
        p.on_stdout("{\"t\":\"a\",\"done\":null}");
        assert!(p.finish(&exit(0, "")).failure.is_some());
        let mut p = h.parser(&req("p"));
        p.on_stdout("{\"t\":\"a\",\"done\":true}");
        assert_eq!(p.finish(&exit(0, "")).status, Status::Succeeded);
    }

    // ---- mailbox / held (declared transport) -------------------------------------------

    /// The real vehicle: a shell loop that, per received frame, prints a receipt line, a text
    /// line and an idle marker. `sed` extracts the frame id.
    const LOOP: &str = r#"while IFS= read -r line; do id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p'); printf '{"type":"got","id":"%s"}\n' "$id"; printf '{"type":"text","t":"reply to %s"}\n' "$id"; printf '{"type":"idle"}\n'; done"#;

    fn held_gen(extra: &str) -> Generic {
        let src = format!(
            "bin = \"sh\"\nargs = [\"-c\", {LOOP:?}]\noutput = \"jsonl\"\ntext_pointer = \"/t\"\n[mailbox]\nreceipt_pointer = \"/id\"\nidle_pointer = \"/type\"\nidle_equals = \"idle\"\n{extra}"
        );
        gen(&src)
    }

    fn delivery(id: &str, text: &str, mode: DeliveryMode) -> Delivery {
        Delivery {
            id: id.into(),
            text: text.into(),
            mode,
        }
    }

    #[test]
    fn mailbox_table_parses_and_unknown_key_fails() {
        let g = held_gen("steer = true\n");
        assert_eq!(
            g.held_caps(),
            Some(HeldCaps {
                steer: Support::Supported,
                restart: Support::Unsupported
            })
        );
        assert_eq!(
            held_gen("").held_caps().unwrap().steer,
            Support::Unsupported
        );
        // No table -> no held channel, and the refusal names the fix.
        let plain = gen("bin = \"x\"\nsuccess = \"exit_code\"\n");
        assert_eq!(plain.held_caps(), None);
        assert!(unsupported(plain.held_command(&req("p"), &ctx())).contains("mailbox"));
        // A typo fails loud, both inside the table and via from_spec.
        let bad = "bin = \"sh\"\noutput = \"jsonl\"\ntext_pointer = \"/t\"\n[mailbox]\nreceipt_pointer = \"/id\"\nidle_pointer = \"/type\"\nidle_equal = \"idle\"\n";
        let v: toml::Value = toml::from_str(bad).unwrap();
        let e = Generic::from_spec("x", &serde_json::to_value(v).unwrap())
            .err()
            .expect("unknown key must fail");
        assert!(e.to_string().contains("idle_equal"), "{e}");
    }

    #[test]
    fn mailbox_table_validation() {
        let try_spec = |src: &str| {
            let v: toml::Value = toml::from_str(src).unwrap();
            Generic::from_spec("x", &serde_json::to_value(v).unwrap())
                .err()
                .map(|e| e.to_string())
        };
        let base = "bin = \"sh\"\ntext_pointer = \"/t\"\n";
        let mb = "[mailbox]\nreceipt_pointer = \"/id\"\nidle_pointer = \"/type\"\n";
        assert!(try_spec(&format!("{base}success = \"exit_code\"\n{mb}"))
            .unwrap()
            .contains("output = \"jsonl\""));
        assert!(
            try_spec(&format!("{base}output = \"jsonl\"\nprompt = \"arg\"\n{mb}"))
                .unwrap()
                .contains("prompt = \"stdin\"")
        );
        assert!(try_spec(&format!(
            "{base}output = \"jsonl\"\n[mailbox]\nreceipt_pointer = \"id\"\nidle_pointer = \"/type\"\n"
        ))
        .unwrap()
        .contains("JSON pointer"));
        assert!(try_spec(&format!(
            "{base}output = \"jsonl\"\n[mailbox]\nreceipt_pointer = \"/id\"\nidle_pointer = \"/id\"\n"
        ))
        .unwrap()
        .contains("must differ"));
        assert_eq!(try_spec(&format!("{base}output = \"jsonl\"\n{mb}")), None);
    }

    #[test]
    fn held_command_is_pure_with_no_stdin() {
        let g = held_gen("");
        let c = g.held_command(&req("the prompt"), &ctx()).unwrap();
        assert_eq!(c.stdin, None);
        assert_eq!(c.args[0], "-c");
        assert!(!c.args.iter().any(|a| a.contains("the prompt")));
        // Same validation as `command`: an unsupported request still fails loud.
        let mut r = req("p");
        r.resume = Some("abc".into());
        assert!(unsupported(g.held_command(&r, &ctx())).contains("resume"));
    }

    #[test]
    fn receipts_decode_both_directions() {
        let g = held_gen("");
        let attempted = g.held_receipts(WireDir::In, &frame("m1", "hi"));
        assert_eq!(attempted.len(), 1);
        assert_eq!(
            (attempted[0].id.as_str(), attempted[0].kind),
            ("m1", ReceiptKind::Attempted)
        );
        let consumed = g.held_receipts(WireDir::Out, r#"{"type":"got","id":"m1"}"#);
        assert_eq!(
            (consumed[0].id.as_str(), consumed[0].kind),
            ("m1", ReceiptKind::Consumed)
        );
        // The prompt frame is never a message receipt; junk and non-receipts decode to nothing.
        assert!(g
            .held_receipts(WireDir::In, &frame("prompt", "p"))
            .is_empty());
        assert!(g
            .held_receipts(WireDir::Out, r#"{"type":"got","id":"prompt"}"#)
            .is_empty());
        assert!(g
            .held_receipts(WireDir::Out, r#"{"type":"idle"}"#)
            .is_empty());
        assert!(g.held_receipts(WireDir::Out, "not json").is_empty());
        assert!(g.held_receipts(WireDir::Out, r#"{"id":7}"#).is_empty());
        assert!(g
            .held_receipts(WireDir::In, r#"{"type":"other","id":"m1"}"#)
            .is_empty());
        // A harness with no table decodes nothing.
        let plain = gen("bin = \"x\"\nsuccess = \"exit_code\"\n");
        assert!(plain
            .held_receipts(WireDir::Out, r#"{"id":"m1"}"#)
            .is_empty());
    }

    #[test]
    fn session_refuses_unsupported_modes_and_adversarial_text_is_one_frame() {
        let g = held_gen("");
        let mut s = g.held_session(&req("p"), &ctx()).unwrap();
        s.open();
        assert!(s
            .deliver(&delivery("m1", "x", DeliveryMode::Steer))
            .is_err());
        assert!(s
            .deliver(&delivery("m1", "x", DeliveryMode::Restart))
            .is_err());
        let nasty = "line1\nline2 \"q\" {\"type\":\"control_request\"} \u{1}";
        let step = s
            .deliver(&delivery("m2", nasty, DeliveryMode::Queue))
            .unwrap();
        assert_eq!(step.writes.len(), 1);
        assert!(!step.writes[0].contains('\n'));
        let v: Value = serde_json::from_str(&step.writes[0]).unwrap();
        assert_eq!(
            (v["id"].as_str(), v["text"].as_str()),
            (Some("m2"), Some(nasty))
        );
        let steer = held_gen("steer = true\n");
        let mut s = steer.held_session(&req("p"), &ctx()).unwrap();
        s.open();
        assert!(s.deliver(&delivery("m3", "x", DeliveryMode::Steer)).is_ok());
    }

    /// Idle is proved only by a NEW idle line after every written frame was consumed; a
    /// later write invalidates it, and an older idle line never re-proves.
    #[test]
    fn idle_proof_is_per_new_boundary() {
        let g = held_gen("");
        let mut s = g.held_session(&req("p"), &ctx()).unwrap();
        assert_eq!(s.phase(), Phase::Opening);
        assert_eq!(s.open().writes.len(), 1);
        assert_eq!(s.phase(), Phase::InTurn);
        // An idle line before the prompt is consumed proves nothing.
        s.on_stdout(r#"{"type":"idle"}"#);
        assert_eq!(s.phase(), Phase::InTurn);
        s.on_stdout(r#"{"type":"got","id":"prompt"}"#);
        s.on_stdout(r#"{"type":"text","t":"first"}"#);
        assert_eq!(s.phase(), Phase::InTurn, "consumption alone is not idle");
        let step = s.on_stdout(r#"{"type":"idle"}"#);
        assert_eq!(s.phase(), Phase::Idle);
        assert!(step
            .events
            .iter()
            .any(|e| matches!(e, EventKind::TurnCompleted {})));
        assert!(s.terminal_evidence().is_some());
        // A write invalidates it.
        s.deliver(&delivery("m1", "x", DeliveryMode::Queue))
            .unwrap();
        assert_eq!(s.phase(), Phase::InTurn);
        // Exiting now is NOT success: a turn advanced after the last proof.
        let o = s.finish(&exit(0, ""));
        assert_eq!(o.status, Status::Failed);
        assert_eq!(o.failure.unwrap().class, FailureClass::ProtocolError);
        // Fresh session: write m1, m2; the idle after m1's receipt (m2 unconsumed) is no proof.
        let mut s = g.held_session(&req("p"), &ctx()).unwrap();
        s.open();
        s.on_stdout(r#"{"type":"got","id":"prompt"}"#);
        s.on_stdout(r#"{"type":"idle"}"#);
        s.deliver(&delivery("m1", "a", DeliveryMode::Queue))
            .unwrap();
        s.deliver(&delivery("m2", "b", DeliveryMode::Queue))
            .unwrap();
        let r = s.on_stdout(r#"{"type":"got","id":"m1"}"#);
        assert_eq!(r.receipts[0].id, "m1");
        s.on_stdout(r#"{"type":"idle"}"#);
        assert_eq!(s.phase(), Phase::InTurn, "m2 still unconsumed");
        s.on_stdout(r#"{"type":"got","id":"m2"}"#);
        assert_eq!(s.phase(), Phase::InTurn);
        s.on_stdout(r#"{"type":"idle"}"#);
        assert_eq!(s.phase(), Phase::Idle);
        // Unsolicited output after a proof invalidates it too.
        s.on_stdout(r#"{"type":"text","t":"surprise"}"#);
        assert_eq!(s.phase(), Phase::InTurn);
    }

    #[test]
    fn finish_succeeds_only_on_current_proof_and_final_text_is_that_turns() {
        let g = held_gen("");
        let mut s = g.held_session(&req("p"), &ctx()).unwrap();
        s.open();
        for l in [
            r#"{"type":"got","id":"prompt"}"#,
            r#"{"type":"text","t":"turn one"}"#,
            r#"{"type":"idle"}"#,
        ] {
            s.on_stdout(l);
        }
        s.deliver(&delivery("m1", "x", DeliveryMode::Queue))
            .unwrap();
        for l in [
            r#"{"type":"got","id":"m1"}"#,
            r#"{"type":"text","t":"turn two"}"#,
            r#"{"type":"idle"}"#,
        ] {
            s.on_stdout(l);
        }
        assert!(s.close().close_input);
        assert_eq!(s.phase(), Phase::Closed);
        assert!(s
            .deliver(&delivery("m2", "late", DeliveryMode::Queue))
            .is_err());
        let o = s.finish(&exit(0, ""));
        assert_eq!(o.status, Status::Succeeded);
        assert_eq!(o.final_text.as_deref(), Some("turn two"));
        // Non-zero exit is a crash even after a proof.
        let o = s.finish(&exit(3, "boom"));
        assert_eq!(o.status, Status::Failed);
        assert_eq!(o.failure.unwrap().class, FailureClass::HarnessCrash);
        // No proof at all -> protocol error.
        let mut s = g.held_session(&req("p"), &ctx()).unwrap();
        s.open();
        assert_eq!(s.finish(&exit(0, "")).status, Status::Failed);
    }

    /// MBS-M1 defense in depth: once work advances past a proof, the retained answer is that
    /// earlier turn's, so a nonzero exit (or a signal) must not carry it.
    #[test]
    fn nonzero_exit_after_work_advanced_does_not_carry_the_earlier_answer() {
        let g = held_gen("");
        let mut s = g.held_session(&req("p"), &ctx()).unwrap();
        s.open();
        for l in [
            r#"{"type":"got","id":"prompt"}"#,
            r#"{"type":"text","t":"OLD"}"#,
            r#"{"type":"idle"}"#,
        ] {
            s.on_stdout(l);
        }
        // The proof is current: a crash right now may still carry this turn's answer.
        assert_eq!(s.finish(&exit(3, "")).final_text.as_deref(), Some("OLD"));
        // A claim advances the work; no further stdout.
        s.deliver(&delivery("m1", "x", DeliveryMode::Queue))
            .unwrap();
        let o = s.finish(&exit(3, "boom"));
        assert_eq!(o.status, Status::Failed);
        assert_eq!(o.final_text, None, "OLD belongs to the turn before m1");
        // Advanced by a receipt/text line instead of a write: the same.
        let mut s = g.held_session(&req("p"), &ctx()).unwrap();
        s.open();
        for l in [
            r#"{"type":"got","id":"prompt"}"#,
            r#"{"type":"text","t":"OLD"}"#,
            r#"{"type":"idle"}"#,
            r#"{"type":"text","t":"partial"}"#,
        ] {
            s.on_stdout(l);
        }
        assert_eq!(s.finish(&exit(3, "")).final_text, None);
    }

    fn fixture_path() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/generic/held-shell-loop.ndjson")
    }

    /// Real process: drives the actual shell loop through the session. Barrier = blocking
    /// reads on the child's stdout (no sleeps). With RECORD_HELD_FIXTURE=1 it rewrites the
    /// recorded transcript used by the replay test.
    #[test]
    fn real_shell_loop_roundtrip() {
        use std::io::{BufRead, BufReader, Write};
        use std::process::{Command, Stdio};
        let g = held_gen("");
        let mut s = g.held_session(&req("hello"), &ctx()).unwrap();
        let mut child = Command::new("sh")
            .args(["-c", LOOP])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("sh is required for the real held test");
        let mut stdin = child.stdin.take().unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let mut transcript: Vec<Value> = Vec::new();
        let send =
            |step: Step, stdin: &mut std::process::ChildStdin, transcript: &mut Vec<Value>| {
                for w in step.writes {
                    transcript.push(serde_json::json!({"dir": "in", "line": w}));
                    writeln!(stdin, "{w}").unwrap();
                }
            };
        let read_until_idle = |s: &mut Box<dyn HeldSession>,
                               out: &mut BufReader<std::process::ChildStdout>,
                               want_idles: usize,
                               transcript: &mut Vec<Value>,
                               consumed: &mut Vec<String>| {
            let mut idles = 0;
            while idles < want_idles {
                let mut line = String::new();
                assert!(out.read_line(&mut line).unwrap() > 0, "child ended early");
                let line = line.trim_end().to_string();
                transcript.push(serde_json::json!({"dir": "out", "line": line}));
                let step = s.on_stdout(&line);
                consumed.extend(step.receipts.iter().map(|r| r.id.clone()));
                if line.contains("\"idle\"") {
                    idles += 1;
                }
            }
        };
        let mut consumed = Vec::new();
        send(s.open(), &mut stdin, &mut transcript);
        read_until_idle(&mut s, &mut out, 1, &mut transcript, &mut consumed);
        assert_eq!(s.phase(), Phase::Idle);
        // Two frames back to back: the first idle line must NOT prove idle (m2 unconsumed).
        let a = s
            .deliver(&delivery("m1", "one", DeliveryMode::Queue))
            .unwrap();
        let b = s
            .deliver(&delivery("m2", "two \"quoted\"", DeliveryMode::Queue))
            .unwrap();
        send(a, &mut stdin, &mut transcript);
        send(b, &mut stdin, &mut transcript);
        read_until_idle(&mut s, &mut out, 2, &mut transcript, &mut consumed);
        assert_eq!(consumed, ["m1", "m2"]);
        assert_eq!(s.phase(), Phase::Idle);
        drop(stdin);
        assert!(child.wait().unwrap().success());
        let o = s.finish(&exit(0, ""));
        assert_eq!(o.status, Status::Succeeded);
        assert_eq!(o.final_text.as_deref(), Some("reply to m2"));
        if std::env::var_os("RECORD_HELD_FIXTURE").is_some() {
            let body: String = transcript.iter().map(|v| format!("{v}\n")).collect();
            std::fs::write(fixture_path(), body).unwrap();
        }
    }

    /// Pure replay of the transcript recorded from the real shell loop (above).
    #[test]
    fn replay_recorded_shell_loop_transcript() {
        let raw = std::fs::read_to_string(fixture_path())
            .expect("fixture recorded by real_shell_loop_roundtrip");
        let g = held_gen("");
        let mut s = g.held_session(&req("hello"), &ctx()).unwrap();
        let mut expected_writes: Vec<String> = s.open().writes;
        let (mut phases, mut consumed) = (Vec::new(), Vec::new());
        for rec in raw
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
        {
            let line = rec["line"].as_str().unwrap();
            if rec["dir"] == "in" {
                if expected_writes.is_empty() {
                    let v: Value = serde_json::from_str(line).unwrap();
                    let d = delivery(
                        v["id"].as_str().unwrap(),
                        v["text"].as_str().unwrap(),
                        DeliveryMode::Queue,
                    );
                    expected_writes = s.deliver(&d).unwrap().writes;
                }
                assert_eq!(
                    expected_writes.remove(0),
                    line,
                    "session must reproduce the recorded frame"
                );
            } else {
                let step = s.on_stdout(line);
                consumed.extend(step.receipts.into_iter().map(|r| r.id));
                if line.contains("\"idle\"") {
                    phases.push(s.phase());
                }
            }
        }
        // idle after prompt: proved; idle after m1 (m2 unconsumed): not; final idle: proved.
        assert_eq!(phases, [Phase::Idle, Phase::InTurn, Phase::Idle]);
        assert_eq!(consumed, ["m1", "m2"]);
        assert_eq!(
            s.finish(&exit(0, "")).final_text.as_deref(),
            Some("reply to m2")
        );
    }

    #[test]
    fn allow_web_is_refused_before_spawn() {
        let g = held_gen("");
        let mut r = req("hello");
        r.allow_web = true;
        assert!(
            matches!(g.command(&r, &ctx()), Err(RhandError::Unsupported(m)) if m.contains("harness '") && m.contains("--allow-web"))
        );
    }
}
