//! rhand harness adapter for codex (`codex exec --json`). Verified against
//! codex-cli 0.163.0 (see fixtures/codex/README.md).
//! Layout: lib.rs (Harness impl + command), parse.rs (live StreamParser),
//! sessions.rs (SessionReader), app_server.rs (held `--mailbox` driver, `codex app-server`). Fixtures live in /fixtures/codex/.

pub mod app_server;
pub mod parse;
pub mod sessions;

use rhand_core::*;
use std::path::PathBuf;

/// Effort values verified in codex 0.163.0's model catalog (`supported_reasoning_levels`
/// for the current gpt-6 family). Older models also accept `minimal`/`none`; pass those
/// through `extra_args` (`-c model_reasoning_effort=minimal`) if needed.
pub const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max", "ultra"];

/// Added to every codex run with a persona. codex 0.163 has no additive file channel
/// (`model_instructions_file` REPLACES the built-in instructions), so the persona rides on
/// argv as `-c developer_instructions=<TOML string>`, which is additive.
pub const PERSONA_ARGV_WARNING: &str =
    "codex persona is passed on argv (-c developer_instructions): it is visible to other local accounts via ps and /proc/<pid>/cmdline while the run lasts; do not put secrets in personas on shared hosts";

/// Linux `MAX_ARG_STRLEN` (32 pages): the longest single argv string, trailing NUL included.
/// A longer one makes `execve` fail with E2BIG.
pub const MAX_ARG_STRLEN: usize = 131_072;

/// File name of the output schema written into the run dir for `--output-schema`.
pub const SCHEMA_FILE: &str = "codex-output-schema.json";

pub struct Codex;

impl Codex {
    pub fn new() -> Self {
        Codex
    }
}

impl Default for Codex {
    fn default() -> Self {
        Codex
    }
}

/// Request env wins over route set, route unset, then ambient. Empty means absent.
fn child_env_var(req: Option<&RunRequest>, name: &str) -> Option<String> {
    let nonempty = |v: String| (!v.is_empty()).then_some(v);
    if let Some(req) = req {
        if let Some(v) = req.env.get(name) {
            return nonempty(v.clone());
        }
        if let Some(route) = &req.route {
            if let Some(v) = route.env_set.get(name) {
                return nonempty(v.clone());
            }
            if route.env_unset.iter().any(|k| k == name) {
                return None;
            }
        }
    }
    std::env::var(name).ok().and_then(nonempty)
}

/// Native HOME fallback when the child has no nonempty HOME; ignore the parent's HOME.
fn passwd_home() -> Option<PathBuf> {
    use std::ffi::CStr;
    let mut size = 1024;
    loop {
        let mut buffer = vec![0u8; size];
        let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut found = std::ptr::null_mut();
        let rc = unsafe {
            libc::getpwuid_r(
                libc::getuid(),
                entry.as_mut_ptr(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut found,
            )
        };
        if rc == libc::ERANGE {
            size = size.checked_mul(2)?;
            continue;
        }
        if rc != 0 || found.is_null() || unsafe { (*found).pw_dir.is_null() } {
            return None;
        }
        use std::os::unix::ffi::OsStrExt;
        let home = unsafe { CStr::from_ptr((*found).pw_dir) };
        return Some(std::ffi::OsStr::from_bytes(home.to_bytes()).into());
    }
}

/// `$CODEX_HOME`, else `$HOME/.codex`, resolved in the child's cwd, for both transports.
pub fn codex_home(req: Option<&RunRequest>) -> Option<PathBuf> {
    let root = child_env_var(req, "CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            child_env_var(req, "HOME")
                .map(PathBuf::from)
                .or_else(passwd_home)
                .map(|h| h.join(".codex"))
        })?;
    if root.is_absolute() {
        return Some(root);
    }
    let cwd = std::env::current_dir().ok()?;
    let cwd = req
        .and_then(|r| r.cwd.as_ref())
        .map(|c| cwd.join(c))
        .unwrap_or(cwd);
    Some(cwd.join(root))
}

/// Native config layers opened by codex-cli 0.165.0 (verified with an offline file trace).
/// Reading extra ancestors is conservative: even an unused header literal is confidential.
fn credential_config_files(req: &RunRequest) -> Vec<PathBuf> {
    let mut files = std::collections::BTreeSet::from([
        PathBuf::from("/etc/codex/config.toml"),
        PathBuf::from("/etc/codex/managed_config.toml"),
        PathBuf::from("/etc/codex/requirements.toml"),
    ]);
    if let Some(home) = codex_home(Some(req)) {
        files.insert(home.join("config.toml"));
    }
    if let Ok(current) = std::env::current_dir() {
        let cwd = req.cwd.as_ref().map(|p| current.join(p)).unwrap_or(current);
        for dir in cwd.ancestors() {
            files.insert(dir.join(".codex/config.toml"));
            if dir.join(".git").exists() {
                break;
            }
        }
        // Native config also projects a linked worktree's cwd into the primary checkout.
        for root in cwd.ancestors() {
            let Ok(dotgit) = std::fs::read_to_string(root.join(".git")) else {
                continue;
            };
            let Some(gitdir) = dotgit.trim().strip_prefix("gitdir: ") else {
                continue;
            };
            let admin = root.join(gitdir);
            let Ok(common) = std::fs::read_to_string(admin.join("commondir")) else {
                break;
            };
            let Ok(common) = admin.join(common.trim()).canonicalize() else {
                break;
            };
            if common.file_name().is_some_and(|name| name == ".git") {
                if let Some(primary) = common.parent() {
                    let projected = primary.join(cwd.strip_prefix(root).expect("ancestor"));
                    for dir in projected.ancestors() {
                        files.insert(dir.join(".codex/config.toml"));
                        if dir == primary {
                            break;
                        }
                    }
                }
            }
            break;
        }
    }
    files.into_iter().collect()
}

/// Best-effort billing evidence: the `auth_mode` field of `$CODEX_HOME/auth.json`
/// (e.g. `chatgpt` = subscription login, `apikey` = API credits). Only that one field
/// is read into the result; tokens are never returned or logged.
pub fn auth_mode(home: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(home.join("auth.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    v.get("auth_mode")
        .and_then(|m| m.as_str())
        .map(str::to_string)
}

/// TOML basic-string literal for a `-c key=<value>` override. codex parses the value as
/// TOML, and falls back to a raw string when parsing fails, so the output must always be a
/// single valid string token. Every char TOML forbids raw in a basic string (U+0000..U+001F
/// and U+007F) is escaped, as are `"` and `\`; all else (including non-ASCII) is literal.
/// JSON escaping is NOT enough: it leaves U+007F raw, which TOML rejects.
fn toml_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => {
                out.push_str(&format!("\\u{:04X}", c as u32))
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Conservatively reported credential, endpoint and billing-project env. Verified
/// against codex-cli 0.165.0 source and binary (fixtures/codex/README.md "Env scrub").
/// `OPENAI_MODEL`/`CODEX_MODEL` are absent; GCP routing requires its provider selected.
pub const BILLING_SENSITIVE_ENV: &[&str] = &[
    "OPENAI_API_KEY",
    "CODEX_API_KEY",
    "CODEX_ACCESS_TOKEN",
    "OPENAI_BASE_URL",
    "OPENAI_ORGANIZATION",
    "OPENAI_PROJECT",
    "CODEX_INTERNAL_ORIGINATOR_OVERRIDE",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_LOCATION",
];

/// Parent-session identity a codex session exports into the commands it runs (found in
/// the 0.163.0 binary next to the tool-env builder). A fresh child must not inherit them.
pub use rhand_core::session_env::CODEX as PARENT_SESSION_ENV;

/// Reject a value that codex could read as a flag, or that smuggles a control
/// character into argv (ids and models may come from untrusted text).
pub fn argv_value<'a>(what: &str, v: &'a str) -> Result<&'a str, RhandError> {
    if v.starts_with('-') || v.contains(['\0', '\r', '\n']) {
        return Err(RhandError::Unsupported(format!(
            "codex {what} {v:?} is not a safe argument (it starts with '-' or contains NUL/CR/LF); pass a plain value"
        )));
    }
    Ok(v)
}

/// Billing from `codex auth.json auth_mode=<m>` evidence: `chatgpt` is the
/// subscription login unless a `CODEX_API_KEY` in the child env overrides it.
pub fn billing_of(evidence: &str, child_env_keys: &[String]) -> Option<Billing> {
    let (_, mode) = evidence.split_once("auth_mode=")?;
    match mode.trim().to_ascii_lowercase().as_str() {
        "chatgpt"
            if child_env_keys.iter().any(|k| {
                matches!(
                    k.as_str(),
                    "CODEX_API_KEY" | "CODEX_ACCESS_TOKEN" | "OPENAI_BASE_URL"
                )
            }) =>
        {
            None
        }
        "chatgpt" => Some(Billing::Subscription),
        "apikey" | "api_key" => Some(Billing::Payg),
        _ => None,
    }
}

fn validate_resume(req: &RunRequest) -> Result<(), Failure> {
    if let Some(id) = &req.resume {
        if id.trim().is_empty() || argv_value("resume id", id).is_err() {
            let mut failure = Failure::new(
                FailureClass::InvalidRequest,
                format!("codex resume id {id:?} is invalid; pass a nonempty native session id, without flag syntax or NUL/CR/LF, or omit --resume to start a fresh session"),
                "adapter",
            );
            failure.native_code = Some("invalid_resume_id".into());
            return Err(failure);
        }
    }
    Ok(())
}

fn add_web_search_args(req: &RunRequest, args: &mut Vec<String>) {
    if req.allow_web {
        args.extend(["-c".into(), "web_search=\"live\"".into()]);
    } else if req.provenance.contains_key("allow_web") {
        args.extend(["-c".into(), "web_search=\"disabled\"".into()]);
    }
}

impl Harness for Codex {
    fn billing_from_evidence(&self, evidence: &str, child_env_keys: &[String]) -> Option<Billing> {
        billing_of(evidence, child_env_keys)
    }

    fn secret_sources(&self, req: &RunRequest) -> SecretSources {
        SecretSources {
            env: vec![
                "OPENAI_API_KEY".into(),
                "CODEX_API_KEY".into(),
                "CODEX_ACCESS_TOKEN".into(),
                "OPENAI_ORGANIZATION".into(),
                "OPENAI_PROJECT".into(),
                "CODEX_INTERNAL_ORIGINATOR_OVERRIDE".into(),
            ],
            config_files: credential_config_files(req),
            config_args: vec!["-c".into(), "--config".into()],
        }
    }

    fn manifest(&self) -> HarnessManifest {
        use Support::*;
        HarnessManifest {
            id: "codex".into(),
            display_name: "Codex CLI".into(),
            default_binary: "codex".into(),
            binary_env: "RHAND_CODEX_BIN".into(),
            efforts: EFFORTS.iter().map(|s| s.to_string()).collect(),
            billing_sensitive_env: BILLING_SENSITIVE_ENV
                .iter()
                .map(|s| s.to_string())
                .collect(),
            capabilities: Capabilities {
                streaming_events: Supported,
                resume: Supported,
                output_schema: Supported,
                persona: Supported,
                effort: Supported,
                perms_read_only: Supported,
                perms_workspace_write: Unverified,
                perms_yolo: Supported,
                usage: Supported,
                // Neither `codex exec --json` nor the rollout file carries a
                // server-reported model: rollout `turn_context.model`,
                // `thread_settings_applied.thread_settings.model` and
                // `world_state.state.model` are the thread's configured settings
                // (they echo `--model`), so they are not served-model evidence
                // Verified on 0.163.0; see docs/HARNESSES.md.
                served_model: Unsupported,
                billing_evidence: Supported,
                session_reader: Supported,
            },
            version_args: vec!["--version".into()],
        }
    }

    fn command(&self, req: &RunRequest, ctx: &LaunchContext) -> Result<CommandSpec, RhandError> {
        validate_resume(req).map_err(|failure| RhandError::Unsupported(failure.message))?;
        let resume = req.resume.as_deref();
        let mut args: Vec<String> = vec!["exec".into()];
        if resume.is_some() {
            args.push("resume".into());
        }
        // Native parity: codex refuses to run outside a git repo / trusted dir and rhand
        // keeps that check. Callers opt out natively: `rhand run ... -- --skip-git-repo-check`.
        args.push("--json".into());

        if let Some(model) = &req.model {
            // `--model=` form (clap, verified on 0.163.0): the value can never be a flag.
            args.push(format!("--model={}", argv_value("model", model)?));
        }
        if let Some(effort) = &req.effort {
            if !EFFORTS.contains(&effort.as_str()) {
                return Err(RhandError::Unsupported(format!(
                    "codex effort '{effort}' is not one of: {} (model-dependent; for another value pass it natively via extra args: -c model_reasoning_effort={effort})",
                    EFFORTS.join(", ")
                )));
            }
            args.extend([
                "-c".into(),
                format!("model_reasoning_effort={}", toml_string(effort)),
            ]);
        }
        match (req.perms, resume.is_some()) {
            (Perms::Native, _) => {}
            (Perms::Yolo, _) => args.push("--dangerously-bypass-approvals-and-sandbox".into()),
            // `codex exec resume` has no --sandbox flag; the config key is the same knob.
            (Perms::ReadOnly, true) => {
                args.extend(["-c".into(), "sandbox_mode=\"read-only\"".into()])
            }
            (Perms::WorkspaceWrite, true) => {
                args.extend(["-c".into(), "sandbox_mode=\"workspace-write\"".into()])
            }
            (Perms::ReadOnly, false) => args.extend(["--sandbox".into(), "read-only".into()]),
            (Perms::WorkspaceWrite, false) => {
                args.extend(["--sandbox".into(), "workspace-write".into()])
            }
        }
        add_web_search_args(req, &mut args);
        // Persona channel: `-c developer_instructions=<TOML string>` on argv. Additive (codex's
        // built-in coding instructions stay), unlike `model_instructions_file`, which replaces
        // them; codex 0.163 has no `developer_instructions_file`. The cost is argv visibility,
        // which every persona run warns about (PERSONA_ARGV_WARNING).
        let mut files = Vec::new();
        if let Some(persona) = &req.persona {
            if resume.is_some() {
                return Err(RhandError::Unsupported(
                    "codex persona on --resume is unverified: a live capture showed persona instructions had no observable effect on a resumed thread. Start a fresh run with the persona, or put the instructions in the prompt".into(),
                ));
            }
            let arg = format!(
                "developer_instructions={}",
                toml_string(&persona.system_prompt)
            );
            // The kernel counts the trailing NUL, and the limit applies to the ENCODED argument.
            if arg.len() >= MAX_ARG_STRLEN {
                return Err(RhandError::Other(format!(
                    "codex persona is too long for argv: the encoded `developer_instructions=...` argument is {} bytes and Linux allows at most {} per argument (MAX_ARG_STRLEN, NUL included). Shorten the persona (quotes, backslashes and control characters grow when escaped) or put the instructions in the prompt",
                    arg.len(),
                    MAX_ARG_STRLEN
                )));
            }
            args.extend(["-c".into(), arg]);
        }
        if let Some(schema) = &req.output_schema {
            let path = ctx.run_dir.join(SCHEMA_FILE);
            files.push((path.clone(), serde_json::to_string_pretty(schema)?));
            args.extend([
                "--output-schema".into(),
                path.to_string_lossy().into_owned(),
            ]);
        }
        args.extend(req.extra_args.iter().cloned());
        // `--` ends options (verified live: `exec resume --json -- <id> -` parses), so the
        // positionals below are never read as flags.
        args.push("--".into());
        if let Some(id) = resume {
            args.push(argv_value("resume id", id)?.to_string());
        }
        // Prompt arrives on stdin.
        args.push("-".into());

        Ok(CommandSpec {
            program: ctx.binary.clone(),
            args,
            stdin: Some(req.prompt.clone()),
            env_set: Default::default(),
            env_unset: session_env::unset(),
            cwd: req.cwd.clone(),
            files,
        })
    }

    /// ISO §1, §2.2 (codex 0.163.0) and the AR HD-M1 sessions depth
    /// (`sessions/YYYY/MM/DD/<file>`). The only harness with a preflight (DESIGN §4): an
    /// empty home makes codex retry 401s for ~14 s (ISO §3). Codex walks AGENTS.md from the
    /// git root down (PROBE 4) and has no known exclude.
    fn home(&self) -> Option<HarnessHome> {
        let loc = |kind, under: &str, under_home: &str, depth| Locator {
            kind,
            env: vec![EnvPath {
                var: "CODEX_HOME".into(),
                under: under.into(),
            }],
            under_home: under_home.into(),
            depth,
        };
        Some(HarnessHome {
            locators: vec![
                loc(LocatorKind::Config, "", ".codex", 1),
                loc(LocatorKind::AuthFile, "auth.json", ".codex/auth.json", 0),
                loc(LocatorKind::Sessions, "sessions", ".codex/sessions", 4),
            ],
            auth_env: vec!["CODEX_API_KEY".into()],
            preflight: true,
            login_args: Some(vec!["login".into()]),
            status_args: vec!["login".into(), "status".into()],
            ancestors: Some(Ancestors {
                from_git_root: true,
                files: vec!["AGENTS.md".into(), "AGENTS.override.md".into()],
            }),
        })
    }

    fn parser(&self, req: &RunRequest) -> Box<dyn StreamParser> {
        let (billing, abort) = app_server::billing_check(req);
        let mut p = parse::CodexParser::new(req.output_schema.is_some(), billing);
        if req.persona.is_some() {
            p.warn(PERSONA_ARGV_WARNING);
        }
        if let Some(f) = abort {
            p.abort_with(f);
        }
        Box::new(p)
    }

    /// Held (`--mailbox`) codex runs use `codex app-server` (mailbox DESIGN §3.3).
    fn held_caps(&self) -> Option<HeldCaps> {
        Some(HeldCaps {
            steer: Support::Supported,
            restart: Support::Supported,
        })
    }

    fn context_enforcement(&self, req: &RunRequest) -> Option<ContextEnforcement> {
        req.mailbox.then_some(ContextEnforcement::ReactiveInterrupt)
    }

    /// Read retained state only after the runtime has validated hosted authority.
    fn preflight(&self, req: &RunRequest) -> Result<(), Failure> {
        match self.preflight_report(req).failure {
            Some(failure) => Err(failure),
            None => Ok(()),
        }
    }

    fn preflight_report(&self, req: &RunRequest) -> PreflightReport {
        if let Err(failure) = validate_resume(req) {
            return PreflightReport {
                failure: Some(failure),
                ..Default::default()
            };
        }
        if req.mailbox {
            if let Err(error) = app_server::git_check(req) {
                let mut failure =
                    Failure::new(FailureClass::InvalidRequest, error.to_string(), "adapter");
                failure.native_code = Some("git_repo_required".into());
                return PreflightReport {
                    failure: Some(failure),
                    ..Default::default()
                };
            }
        }
        let (evidence, failure) = app_server::billing_check(req);
        let keys: Vec<String> = BILLING_SENSITIVE_ENV
            .iter()
            .filter(|key| child_env_var(Some(req), key).is_some())
            .map(|key| key.to_string())
            .collect();
        let billing = evidence.as_deref().and_then(|e| billing_of(e, &keys));
        let source = codex_home(Some(req)).map(|home| home.join("auth.json"));
        let billing_evidence = evidence.map(|e| match &source {
            Some(source) => format!("{e}; source={}", source.display()),
            None => e,
        });
        PreflightReport {
            billing,
            billing_evidence,
            failure,
        }
    }

    /// Stage 1, pure: `app-server --listen stdio://` + extra args (`--skip-git-repo-check`
    /// consumed); refuses a `-c` that collides with an RPC-set field.
    fn held_command(
        &self,
        req: &RunRequest,
        ctx: &LaunchContext,
    ) -> Result<CommandSpec, RhandError> {
        app_server::command(req, ctx)
    }

    /// Stage 2, after the hosted checks: the git check and the billing reader run here.
    fn held_session(
        &self,
        req: &RunRequest,
        ctx: &LaunchContext,
    ) -> Result<Box<dyn HeldSession>, RhandError> {
        app_server::session(req, ctx)
    }

    fn held_receipts(&self, dir: WireDir, line: &str) -> Vec<Receipt> {
        app_server::receipts(dir, line)
    }

    fn sessions(&self) -> Option<Box<dyn SessionReader>> {
        codex_home(None).map(|h| {
            Box::new(sessions::CodexSessions::new(h.join("sessions"))) as Box<dyn SessionReader>
        })
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn resume_ids_are_validated_before_launch() {
        let mut request = req();
        for id in ["", " ", "\t", "\u{2003}", "--latest", "bad\nid"] {
            request.resume = Some(id.into());
            let failure = Codex.preflight(&request).expect_err(id);
            assert_eq!(failure.class, FailureClass::InvalidRequest, "{id:?}");
            assert_eq!(failure.native_code.as_deref(), Some("invalid_resume_id"));
            assert!(Codex.command(&request, &ctx()).is_err(), "{id:?}");
            assert!(Codex.held_command(&request, &ctx()).is_err(), "{id:?}");
            assert!(Codex.held_session(&request, &ctx()).is_err(), "{id:?}");
        }
        request.resume = Some("saved-thread-name".into());
        Codex.preflight(&request).unwrap();
        Codex.command(&request, &ctx()).unwrap();
    }
    use super::*;

    fn ctx() -> LaunchContext {
        LaunchContext {
            binary: "/bin/codex".into(),
            run_dir: "/runs/r1".into(),
        }
    }

    fn req() -> RunRequest {
        RunRequest {
            prompt: "hi".into(),
            harness: "codex".into(),
            ..Default::default()
        }
    }

    #[test]
    fn native_minimal_command_uses_stdin() {
        let spec = Codex.command(&req(), &ctx()).unwrap();
        // Native parity: no --skip-git-repo-check unless the caller passes it.
        assert_eq!(spec.args, ["exec", "--json", "--", "-"]);
        assert_eq!(spec.stdin.as_deref(), Some("hi"));
        assert!(spec.files.is_empty());
    }

    #[test]
    fn full_fresh_command() {
        let mut r = req();
        r.model = Some("gpt-6-luna".into());
        r.effort = Some("low".into());
        r.perms = Perms::ReadOnly;
        r.persona = Some(Persona {
            name: "p".into(),
            system_prompt: "Say \"hi\"\nalways".into(),
            source: None,
        });
        r.output_schema = Some(serde_json::json!({"type":"object"}));
        r.extra_args = vec!["--ephemeral".into()];
        r.cwd = Some("/work".into());
        let spec = Codex.command(&r, &ctx()).unwrap();
        assert_eq!(
            spec.args,
            [
                "exec",
                "--json",
                "--model=gpt-6-luna",
                "-c",
                "model_reasoning_effort=\"low\"",
                "--sandbox",
                "read-only",
                "-c",
                "developer_instructions=\"Say \\\"hi\\\"\\nalways\"",
                "--output-schema",
                "/runs/r1/codex-output-schema.json",
                "--ephemeral",
                "--",
                "-"
            ]
        );
        // Only the schema file is written; the persona is argv-only.
        assert_eq!(spec.files.len(), 1);
        assert_eq!(
            spec.files[0].0,
            PathBuf::from("/runs/r1/codex-output-schema.json")
        );
        assert!(
            !spec
                .args
                .iter()
                .any(|a| a.contains("model_instructions_file")),
            "the file channel replaces codex's built-in instructions and must not be used"
        );
        assert_eq!(spec.cwd, Some(PathBuf::from("/work")));
    }

    #[test]
    fn resume_command_uses_config_sandbox() {
        let mut r = req();
        r.resume = Some("01a161f4-ad47".into());
        r.perms = Perms::WorkspaceWrite;
        let spec = Codex.command(&r, &ctx()).unwrap();
        assert_eq!(
            spec.args,
            [
                "exec",
                "resume",
                "--json",
                "-c",
                "sandbox_mode=\"workspace-write\"",
                "--",
                "01a161f4-ad47",
                "-"
            ]
        );
        r.perms = Perms::Yolo;
        let spec = Codex.command(&r, &ctx()).unwrap();
        assert!(spec
            .args
            .contains(&"--dangerously-bypass-approvals-and-sandbox".to_string()));
    }

    #[test]
    fn skip_git_repo_check_is_an_explicit_opt_in() {
        let mut r = req();
        r.extra_args = vec!["--skip-git-repo-check".into()];
        assert_eq!(
            Codex.command(&r, &ctx()).unwrap().args,
            ["exec", "--json", "--skip-git-repo-check", "--", "-"]
        );
    }

    #[test]
    fn flag_like_or_control_values_are_rejected() {
        for bad in ["-x", "--config=evil", "a\nb", "a\rb", "a\0b"] {
            let mut r = req();
            r.model = Some(bad.into());
            assert!(
                matches!(Codex.command(&r, &ctx()), Err(RhandError::Unsupported(m)) if m.contains("not a safe argument")),
                "model {bad:?}"
            );
            let mut r = req();
            r.resume = Some(bad.into());
            assert!(
                matches!(Codex.command(&r, &ctx()), Err(RhandError::Unsupported(_))),
                "resume {bad:?}"
            );
        }
    }

    #[test]
    fn persona_runs_warn_that_the_persona_is_on_argv() {
        let mut r = req();
        let out = Codex.parser(&r).finish(&ExitInfo::default());
        assert!(
            !out.warnings.iter().any(|w| w.contains("argv")),
            "{:?}",
            out.warnings
        );
        r.persona = Some(Persona {
            name: "p".into(),
            system_prompt: "s".into(),
            source: None,
        });
        let out = Codex.parser(&r).finish(&ExitInfo {
            code: Some(1),
            ..Default::default()
        });
        assert!(
            out.warnings.contains(&PERSONA_ARGV_WARNING.to_string()),
            "{:?}",
            out.warnings
        );
        assert!(
            PERSONA_ARGV_WARNING.contains("other local accounts")
                && PERSONA_ARGV_WARNING.contains("secrets"),
            "{PERSONA_ARGV_WARNING}"
        );
    }

    fn persona_req(text: &str) -> RunRequest {
        let mut r = req();
        r.persona = Some(Persona {
            name: "p".into(),
            system_prompt: text.into(),
            source: None,
        });
        r
    }

    /// Parse an argv `-c` override the way codex does (`key=<TOML value>`, split at the
    /// first `=`), returning the whole document so tests can assert it has exactly one key.
    fn parse_override(arg: &str) -> toml::Table {
        let (key, value) = arg.split_once('=').expect("override has '='");
        toml::from_str(&format!("{key} = {value}"))
            .unwrap_or_else(|e| panic!("override {arg:?} is not valid TOML: {e}"))
    }

    /// The persona override argument, after asserting it is the single
    /// `-c developer_instructions=...` pair in argv.
    fn persona_override(text: &str) -> String {
        let spec = Codex.command(&persona_req(text), &ctx()).unwrap();
        let hits: Vec<usize> = (0..spec.args.len())
            .filter(|&i| spec.args[i].starts_with("developer_instructions="))
            .collect();
        assert_eq!(hits.len(), 1, "{:?}", spec.args);
        assert_eq!(spec.args[hits[0] - 1], "-c");
        spec.args[hits[0]].clone()
    }

    fn assert_round_trips(text: &str) {
        let arg = persona_override(text);
        assert!(
            !arg.contains(['\0', '\n', '\r']),
            "raw NUL/CR/LF reached argv: {arg:?}"
        );
        let doc = parse_override(&arg);
        assert_eq!(doc.len(), 1, "extra keys injected: {doc:?}");
        assert_eq!(
            doc.get("developer_instructions"),
            Some(&toml::Value::String(text.to_string())),
            "persona {text:?} did not round-trip; argv was {arg:?}"
        );
    }

    #[test]
    fn hostile_persona_text_round_trips_as_the_only_string_key() {
        let cases = [
            "plain",
            "",
            "say \"hi\"",
            "back\\slash \\\" \\n \\u0041 \\",
            "line1\nline2\r\nline3\ttab",
            "a = b",
            "[table]\nx = 1",
            "[[array]]",
            "{ inline = true }",
            "# comment",
            "\"\n[evil]\nmodel = \"gpt-x\"\n#",
            "\" \nsandbox_mode = \"danger-full-access\"\n\"",
            "\"\"\"",
            "'''",
            "'single'",
            "--config=evil",
            "-c model=x",
            "-",
            "\u{7f}del",
            "nul\0byte",
            "bell\u{7}esc\u{1b}[31mred\u{1b}[0m",
            "\u{8}\u{c}\u{b}",
            "caf\u{e9} \u{65e5}\u{672c}\u{8a9e} \u{1f600} \u{2028}\u{2029} \u{feff}",
            "\\\"",
            "ends with backslash \\",
        ];
        for text in cases {
            assert_round_trips(text);
        }
    }

    #[test]
    fn every_char_below_u0300_round_trips() {
        for cp in 0u32..0x300 {
            let c = char::from_u32(cp).unwrap();
            assert_round_trips(&format!("a{c}b"));
            assert_round_trips(&c.to_string());
        }
    }

    #[test]
    fn pseudo_random_persona_text_round_trips() {
        // xorshift: deterministic, no dependency. Biased toward TOML-significant characters.
        let alphabet: Vec<char> = "\"\\'\n\r\t\0\u{7f}=[]{}#-, .\u{e9}\u{1f600}ab01"
            .chars()
            .collect();
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..2000 {
            let len = next() % 40;
            let text: String = (0..len)
                .map(|_| alphabet[(next() % alphabet.len() as u64) as usize])
                .collect();
            assert_round_trips(&text);
        }
    }

    #[test]
    fn effort_override_is_valid_single_key_toml() {
        let mut r = req();
        r.effort = Some("low".into());
        let spec = Codex.command(&r, &ctx()).unwrap();
        let i = spec.args.iter().position(|a| a == "-c").unwrap();
        let doc = parse_override(&spec.args[i + 1]);
        assert_eq!(doc.len(), 1);
        assert_eq!(
            doc["model_reasoning_effort"],
            toml::Value::String("low".into())
        );
    }

    #[test]
    fn persona_size_limit_is_checked_on_the_encoded_argument() {
        // MAX_ARG_STRLEN; the kernel counts the trailing NUL, so the argument may be 131071 bytes.
        const LIMIT: usize = 131_072;
        let overhead = "developer_instructions=\"\"".len();
        let fits = "a".repeat(LIMIT - 1 - overhead);
        assert_eq!(persona_override(&fits).len() + 1, LIMIT);
        let e = Codex
            .command(&persona_req(&"a".repeat(LIMIT - overhead)), &ctx())
            .unwrap_err();
        // Not `Unsupported`: the supervisor maps every other adapter error to invalid_request.
        assert!(matches!(e, RhandError::Other(_)), "{e:?}");
        let m = e.to_string();
        assert!(
            m.contains("131072")
                && m.contains("MAX_ARG_STRLEN")
                && m.contains("developer_instructions"),
            "{m}"
        );
        // Escapes count: 65_536 newlines encode to 131_072 bytes of `\n` alone.
        assert!(Codex
            .command(&persona_req(&"\n".repeat(65_536)), &ctx())
            .is_err());
    }

    #[test]
    fn persona_with_resume_stays_unsupported_and_names_the_reason() {
        let mut r = persona_req("s");
        r.resume = Some("x".into());
        let e = Codex.command(&r, &ctx()).unwrap_err();
        assert!(
            matches!(&e, RhandError::Unsupported(m) if m.contains("--resume")),
            "{e:?}"
        );
    }

    #[test]
    fn unsupported_asks_fail_loud() {
        let mut r = req();
        r.effort = Some("turbo".into());
        let e = Codex.command(&r, &ctx()).unwrap_err().to_string();
        assert!(
            e.contains("unsupported") && e.contains("model_reasoning_effort"),
            "{e}"
        );
        let mut r = req();
        r.resume = Some("x".into());
        r.persona = Some(Persona {
            name: "p".into(),
            system_prompt: "s".into(),
            source: None,
        });
        assert!(matches!(
            Codex.command(&r, &ctx()),
            Err(RhandError::Unsupported(_))
        ));
    }

    #[test]
    fn home_facts_match_the_pinned_binary() {
        let h = Codex.home().expect("codex declares locators");
        let find = |kind: LocatorKind| h.locators.iter().find(|l| l.kind == kind).unwrap();
        for (kind, under, depth) in [
            (LocatorKind::Config, "", 1),
            (LocatorKind::AuthFile, "auth.json", 0),
            (LocatorKind::Sessions, "sessions", 4),
        ] {
            let l = find(kind);
            assert_eq!(l.env.len(), 1);
            assert_eq!(
                (l.env[0].var.as_str(), l.env[0].under.as_str()),
                ("CODEX_HOME", under)
            );
            assert_eq!(l.depth, depth, "{kind:?}");
        }
        assert_eq!(find(LocatorKind::AuthFile).under_home, ".codex/auth.json");
        assert!(h.preflight, "codex is the only harness with a preflight");
        assert_eq!(h.auth_env, ["CODEX_API_KEY"]);
        assert_eq!(h.login_args, Some(vec!["login".into()]));
        assert_eq!(h.status_args, ["login", "status"]);
        assert!(h.ancestors.expect("codex ancestor rule").from_git_root);
        assert!(Codex.ancestor_exclusion(&["/x".into()]).is_none());
    }

    #[test]
    fn auth_mode_reads_only_mode() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join("auth.json"),
            r#"{"auth_mode":"chatgpt","tokens":{"access_token":"SECRET"}}"#,
        )
        .unwrap();
        assert_eq!(auth_mode(d.path()).as_deref(), Some("chatgpt"));
        let mut r = req();
        r.env
            .insert("CODEX_HOME".into(), d.path().to_string_lossy().into());
        assert_eq!(codex_home(Some(&r)).unwrap(), d.path());
    }

    #[test]
    fn allow_web_adds_live_web_search_config_on_exec_and_held() {
        let base = Codex.command(&req(), &ctx()).unwrap();
        assert!(!base.args.iter().any(|a| a.contains("web_search")));

        for resume in [None, Some("01967d4c-1111-7000-8000-000000000001".into())] {
            let mut r = req();
            r.allow_web = true;
            r.resume = resume;
            let spec = Codex.command(&r, &ctx()).unwrap();
            assert!(
                spec.args
                    .windows(2)
                    .any(|w| w == ["-c", "web_search=\"live\""]),
                "{:?}",
                spec.args
            );
        }

        let mut held = req();
        held.allow_web = true;
        let held_spec = Codex.held_command(&held, &ctx()).unwrap();
        assert!(
            held_spec
                .args
                .windows(2)
                .any(|w| w == ["-c", "web_search=\"live\""]),
            "{:?}",
            held_spec.args
        );
    }
}

#[cfg(test)]
mod billing_tests {
    use super::*;

    #[test]
    fn billing_from_native_evidence() {
        assert_eq!(
            billing_of("codex auth.json auth_mode=chatgpt", &[]),
            Some(Billing::Subscription)
        );
        assert_eq!(
            billing_of("codex auth.json auth_mode=apikey", &[]),
            Some(Billing::Payg)
        );
        assert_eq!(
            billing_of(
                "codex auth.json auth_mode=chatgpt",
                &["CODEX_API_KEY".to_string()]
            ),
            None
        );
        assert_eq!(billing_of("codex auth.json auth_mode=weird", &[]), None);
    }
}
