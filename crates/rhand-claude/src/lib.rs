//! rhand harness adapter for Claude Code (`claude -p --output-format stream-json`).
//! Layout: lib.rs (Harness impl + command), parse.rs (live StreamParser),
//! sessions.rs (SessionReader). Fixtures live in /fixtures/claude/ (see its README
//! for the harness version and capture commands).

use rhand_core::*;
use std::collections::HashSet;

pub mod held;
pub mod parse;
pub mod provenance;
pub mod sessions;

pub use held::ClaudeHeld;
pub use parse::ClaudeParser;
pub use sessions::ClaudeSessions;

/// Native `--effort` vocabulary (claude --help, 2.1.308).
pub const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
const READ_ONLY_TOOLS: &str = "Bash,Read,Glob,Grep";

fn read_only_args(extra_args: &[String]) -> Result<Option<(usize, &str)>, Failure> {
    let refuse = |reason: String| {
        let mut failure = Failure::new(
            FailureClass::InvalidRequest,
            format!(
                "Claude read-only refused {reason}. Allowed forms (separate arguments, once each): --tools <comma-separated subset of {READ_ONLY_TOOLS} or empty string>, --max-budget-usd <positive decimal without a sign or exponent>, --system-prompt <nonempty text without a leading dash>, --setting-sources \"\", --restricted, --safe-mode, --disable-slash-commands."
            ),
            "adapter",
        );
        failure.native_code = Some("read_only_args".into());
        failure
    };
    let mut args = extra_args.iter().map(String::as_str).enumerate();
    let mut seen = HashSet::new();
    let mut tools = None;
    let mut skips_settings = None;
    while let Some((index, arg)) = args.next() {
        if !seen.insert(arg) {
            return Err(refuse(format!("repeated option {arg:?}")));
        }
        let valid: fn(&str) -> bool = match arg {
            "--tools" => |v| {
                v.is_empty()
                    || v.split(',')
                        .all(|name| READ_ONLY_TOOLS.split(',').any(|tool| tool == name))
            },
            "--max-budget-usd" => |v| {
                v.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                    && v.bytes().filter(|&b| b == b'.').count() <= 1
                    && v.bytes().any(|b| matches!(b, b'1'..=b'9'))
            },
            "--system-prompt" => |v| !v.is_empty() && !v.starts_with('-'),
            "--setting-sources" => str::is_empty,
            "--restricted" | "--safe-mode" => {
                skips_settings.get_or_insert(arg);
                continue;
            }
            "--disable-slash-commands" => continue,
            _ => {
                let reason = match arg.split_once('=') {
                    Some((flag, _)) => format!("{flag:?}: option=value form is not allowed"),
                    None => format!("argument {arg:?}: not on the list"),
                };
                return Err(refuse(reason));
            }
        };
        let Some((_, value)) = args.next().filter(|(_, value)| valid(value)) else {
            return Err(refuse(format!("{arg}: missing or invalid value")));
        };
        if arg == "--tools" {
            tools = Some((index, value));
        } else if arg == "--setting-sources" {
            skips_settings.get_or_insert(arg);
        }
    }
    let has_bash = tools.is_none_or(|(_, v)| v.split(',').any(|name| name == "Bash"));
    if let Some(arg) = skips_settings.filter(|_| has_bash) {
        return Err(refuse(format!(
            "{arg}: requires --tools with a value that excludes Bash"
        )));
    }
    Ok(tools)
}

/// Ambient env that changes claude's provider, endpoint, auth or billing. Every name was
/// found in the claude 2.1.308 binary (fixtures/claude/README.md "Env scrub"). Reported as
/// `route.conflicts` when inherited from the parent and not set by the route.
pub const PROVIDER_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_CUSTOM_HEADERS",
    "ANTHROPIC_UNIX_SOCKET",
    "ANTHROPIC_IDENTITY_TOKEN",
    "ANTHROPIC_IDENTITY_TOKEN_FILE",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
    "CLAUDE_CODE_USE_GATEWAY",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_GATEWAY_TOKEN",
    "CLAUDE_CODE_GATEWAY_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_HOST_AUTH_ENV_VAR",
    "CLAUDE_CODE_HOST_CREDS_FILE",
    "ANTHROPIC_AWS_API_KEY",
    "ANTHROPIC_AWS_BASE_URL",
    "ANTHROPIC_AWS_WORKSPACE_ID",
    "ANTHROPIC_BEDROCK_BASE_URL",
    "ANTHROPIC_BEDROCK_MANTLE_BASE_URL",
    "ANTHROPIC_FOUNDRY_API_KEY",
    "ANTHROPIC_FOUNDRY_AUTH_TOKEN",
    "ANTHROPIC_FOUNDRY_BASE_URL",
    "ANTHROPIC_FOUNDRY_RESOURCE",
    "ANTHROPIC_GOOGLE_CLOUD_BASE_URL",
    "ANTHROPIC_GOOGLE_CLOUD_PROJECT",
    "ANTHROPIC_VERTEX_BASE_URL",
    "ANTHROPIC_VERTEX_PROJECT_ID",
    // Appends `client-app/<X>` to the user agent (Claude Code 2.1.294).
    "CLAUDE_AGENT_SDK_CLIENT_APP",
];

/// Model-routing env: claude rewrites an alias (opus/sonnet/haiku/fable) or a subagent's
/// model through these. Reported as conflicts, never
/// stripped: routes such as a coding plan legitimately set them.
pub const MODEL_ROUTING_ENV: &[&str] = &[
    "ANTHROPIC_MODEL",
    "ANTHROPIC_DEFAULT_MODEL",
    "ANTHROPIC_SMALL_FAST_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_DEFAULT_FABLE_MODEL",
    "CLAUDE_CODE_SUBAGENT_MODEL",
    "CLAUDE_CODE_WORKFLOW_SUBAGENT_MODEL",
];

/// Parent-session identity a Claude Code session exports into its tools. A fresh rhand
/// child must not inherit them, or it believes it is nested in (or messages) the
/// parent's session. All found in the 2.1.308 binary; most observed set in a live CC
/// 2.1.308 Bash tool on 2026-10-21. Routes re-inject anything they need via env_set.
pub use rhand_core::session_env::CLAUDE as PARENT_SESSION_ENV;

/// Everything reported as a conflict when inherited: provider/billing then model routing.
pub fn billing_sensitive_env() -> Vec<String> {
    PROVIDER_ENV
        .iter()
        .chain(MODEL_ROUTING_ENV)
        .map(|s| s.to_string())
        .collect()
}

/// File name (inside the run dir) the persona is written to before launch.
pub const PERSONA_FILE: &str = "claude-persona.md";

pub struct Claude;

/// Billing from claude's `system/init` `apiKeySource` evidence plus the child env
/// key NAMES. `none` means the claude.ai login, unless a proxy/coding-plan or
/// cloud-provider env is present (then the route's declaration must stand).
pub fn billing_of(evidence: &str, child_env_keys: &[String]) -> Option<Billing> {
    let src = evidence.strip_prefix("apiKeySource: ")?.trim();
    let has = |k: &str| child_env_keys.iter().any(|x| x == k);
    // Any provider/endpoint/credential switch other than the API key itself (which
    // apiKeySource names) means `none` no longer proves the claude.ai login.
    let redirected = PROVIDER_ENV
        .iter()
        .filter(|k| !matches!(**k, "ANTHROPIC_API_KEY" | "CLAUDE_AGENT_SDK_CLIENT_APP"));
    if redirected.into_iter().any(|k| has(k)) {
        return None;
    }
    let env_key = !src.is_empty()
        && src
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    match src {
        "none" => Some(Billing::Subscription),
        "apiKeyHelper" => Some(Billing::Payg),
        _ if env_key => Some(Billing::Payg),
        _ => None,
    }
}

/// Reject a value the native CLI could read as a flag, or that smuggles a control
/// character into argv (ids and models may come from untrusted text).
pub fn argv_value<'a>(what: &str, v: &'a str) -> Result<&'a str, RhandError> {
    if v.starts_with('-') || v.contains(['\0', '\r', '\n']) {
        return Err(RhandError::Unsupported(format!(
            "claude {what} {v:?} is not a safe argument (it starts with '-' or contains NUL/CR/LF); pass a plain value"
        )));
    }
    Ok(v)
}

fn validate_resume(req: &RunRequest) -> Result<(), Failure> {
    if let Some(id) = &req.resume {
        if id.trim().is_empty() || argv_value("resume id", id).is_err() || !held::is_uuid_shaped(id)
        {
            let mut failure = Failure::new(
                FailureClass::InvalidRequest,
                format!("claude resume id {id:?} is invalid; it is blank, unsafe, or not a session UUID; pass the exact UUID reported by rhand (not a title or prefix; provenance requires it), without flag syntax or NUL/CR/LF, or omit --resume to start a fresh session"),
                "adapter",
            );
            failure.native_code = Some("invalid_resume_id".into());
            return Err(failure);
        }
    }
    Ok(())
}

impl Harness for Claude {
    fn billing_from_evidence(&self, evidence: &str, child_env_keys: &[String]) -> Option<Billing> {
        billing_of(evidence, child_env_keys)
    }

    fn manifest(&self) -> HarnessManifest {
        use Support::*;
        HarnessManifest {
            id: "claude".into(),
            display_name: "Claude Code".into(),
            default_binary: "claude".into(),
            binary_env: "RHAND_CLAUDE_BIN".into(),
            efforts: EFFORTS.iter().map(|s| s.to_string()).collect(),
            billing_sensitive_env: billing_sensitive_env(),
            // Each `Supported` below is backed by a live capture in fixtures/claude/.
            capabilities: Capabilities {
                streaming_events: Supported,      // success.ndjson, tool-use.ndjson
                resume: Supported,                // resume.ndjson (same session_id, recalled reply)
                output_schema: Supported, // structured-output.ndjson (result.structured_output)
                persona: Supported,       // persona-file-accept-edits.ndjson (PERSONA_OK echoed)
                effort: Supported, // resume.ndjson ran with --effort low (accepted; effect not measurable)
                perms_read_only: Supported, // resume.ndjson init.permissionMode == "plan"
                perms_workspace_write: Supported, // persona-file-accept-edits.ndjson init.permissionMode == "acceptEdits"
                perms_yolo: Supported, // tool-use.ndjson init.permissionMode == "bypassPermissions"
                usage: Supported,      // result.usage + total_cost_usd
                served_model: Supported, // assistant message.model
                billing_evidence: Supported, // init.apiKeySource
                session_reader: Supported, // fixtures/claude/sessions + real store smoke
            },
            version_args: vec!["--version".into()],
        }
    }

    fn isolates_mcp(&self) -> bool {
        true
    }

    fn command(&self, req: &RunRequest, ctx: &LaunchContext) -> Result<CommandSpec, RhandError> {
        validate_resume(req).map_err(|failure| RhandError::Unsupported(failure.message))?;
        let mut args: Vec<String> = ["-p", "--output-format", "stream-json", "--verbose"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let mut files = Vec::new();

        // `--opt=value` forms (verified on 2.1.308: live --model=/--resume= capture,
        // `--effort=turbo` parsed as the effort value) so a value is never a flag.
        // Rationale (not argv) derived from claude-agent-sdk-python
        // `_internal/transport/subprocess_cli.py` `_build_command` (MIT).
        if let Some(model) = &req.model {
            args.push(format!("--model={}", argv_value("model", model)?));
        }
        if let Some(effort) = &req.effort {
            if !EFFORTS.contains(&effort.as_str()) {
                return Err(RhandError::Unsupported(format!(
                    "claude effort '{effort}' is not a native level; use one of: {}",
                    EFFORTS.join(", ")
                )));
            }
            args.push(format!("--effort={effort}"));
        }
        let tools = if req.perms == Perms::ReadOnly {
            read_only_args(&req.extra_args)
        } else {
            Ok(None)
        };
        match req.perms {
            Perms::Native => {}
            // Claude applies its native plan permissions to the remaining Bash tool.
            Perms::ReadOnly => {
                args.extend(["--permission-mode".into(), "plan".into()]);
                let value = match tools {
                    Ok(Some((_, value))) => value,
                    _ => READ_ONLY_TOOLS,
                };
                args.push(format!("--tools={value}"));
            }
            Perms::WorkspaceWrite => {
                args.extend(["--permission-mode".into(), "acceptEdits".into()])
            }
            Perms::Yolo => args.push("--dangerously-skip-permissions".into()),
        }
        if req.perms == Perms::ReadOnly && !req.allow_mcp {
            args.extend([
                "--strict-mcp-config".into(),
                "--mcp-config".into(),
                "{\"mcpServers\":{}}".into(),
            ]);
        }
        if req.allow_web {
            if req.perms == Perms::ReadOnly {
                return Err(RhandError::Unsupported(format!(
                    "claude refuses --allow-web with --perms read-only: read-only fixes built-in tools to --tools={READ_ONLY_TOOLS} (excluding WebSearch and WebFetch) and rhand will not widen read-only silently; drop --allow-web to stay read-only, or choose --perms native, --perms workspace-write, or --perms yolo"
                )));
            }
            args.extend([
                "--allowedTools".into(),
                "WebSearch".into(),
                "WebFetch".into(),
            ]);
        }
        if let Some(persona) = &req.persona {
            // A file, not argv: no MAX_ARG_STRLEN limit and no `ps` exposure.
            let path = ctx.run_dir.join(PERSONA_FILE);
            files.push((path.clone(), persona.system_prompt.clone()));
            args.push("--append-system-prompt-file".into());
            args.push(path.to_string_lossy().into_owned());
        }
        if let Some(schema) = &req.output_schema {
            args.push("--json-schema".into());
            args.push(serde_json::to_string(schema)?);
        }
        // Provenance (provenance.rs): the stamp names the transcript's own id, known before
        // spawn. Resume keeps the id (live: `-p --resume` appends to the same file); a fresh run
        // mints it. `-p --resume` also accepts a session TITLE (live, 2.1.317), whose id rhand
        // could not know, so only a UUID resumes.
        let session_id = match &req.resume {
            Some(id) => {
                let id = argv_value("resume id", id)?;
                args.push(format!("--resume={id}"));
                id.to_string()
            }
            None => {
                let id = held::fresh_uuid();
                args.push(format!("--session-id={id}"));
                id
            }
        };
        args.push("--settings".into());
        args.push(provenance::stamp_settings(&session_id)?.to_string());
        match tools {
            Ok(Some((index, _))) => {
                args.extend_from_slice(&req.extra_args[..index]);
                args.extend_from_slice(&req.extra_args[index + 2..]);
            }
            Ok(None) => args.extend_from_slice(&req.extra_args),
            // Command previews must not include any rejected caller arguments.
            Err(_) => {}
        }

        Ok(CommandSpec {
            program: ctx.binary.clone(),
            args,
            stdin: Some(req.prompt.clone()),
            env_set: req.env.clone(),
            env_unset: session_env::unset(),
            cwd: req.cwd.clone(),
            files,
        })
    }

    /// ISO §1, §2.1 (claude 2.1.309). No preflight: claude fails natively and typed in about a
    /// second, and has more auth paths than files and variables show (DESIGN §4).
    fn home(&self) -> Option<HarnessHome> {
        let loc = |kind, env: &[(&str, &str)], under_home: &str, depth| Locator {
            kind,
            env: env
                .iter()
                .map(|(var, under)| EnvPath {
                    var: (*var).into(),
                    under: (*under).into(),
                })
                .collect(),
            under_home: under_home.into(),
            depth,
        };
        Some(HarnessHome {
            locators: vec![
                loc(
                    LocatorKind::Config,
                    &[("CLAUDE_CONFIG_DIR", "")],
                    ".claude",
                    3,
                ),
                loc(
                    LocatorKind::AuthFile,
                    &[("CLAUDE_CONFIG_DIR", ".credentials.json")],
                    ".claude/.credentials.json",
                    0,
                ),
                // Lands inside the config dir when relocated; a fresh one is created there.
                loc(
                    LocatorKind::Config,
                    &[("CLAUDE_CONFIG_DIR", ".claude.json")],
                    ".claude.json",
                    0,
                ),
                // The Anthropic profile store: both redirects live-traced (ISO §2.1).
                loc(
                    LocatorKind::Config,
                    &[
                        ("ANTHROPIC_CONFIG_DIR", ""),
                        ("XDG_CONFIG_HOME", "anthropic"),
                    ],
                    ".config/anthropic",
                    2,
                ),
            ],
            auth_env: vec!["CLAUDE_CODE_OAUTH_TOKEN".into(), "ANTHROPIC_API_KEY".into()],
            preflight: false,
            login_args: Some(vec!["auth".into(), "login".into()]),
            status_args: vec!["auth".into(), "status".into(), "--json".into()],
            // Loads project instructions from every ancestor of the cwd (PROBE 2, DESIGN §3.7).
            ancestors: Some(Ancestors {
                from_git_root: false,
                files: [
                    "CLAUDE.md",
                    "CLAUDE.local.md",
                    "AGENTS.md",
                    ".claude/**",
                    ".agents/**",
                ]
                .map(String::from)
                .to_vec(),
            }),
        })
    }

    /// `--settings '{"claudeMdExcludes":[...]}'` merges additively with the host's settings
    /// (PROBE 3c, 5); a second `--settings` replaces the first (PROBE 3e), and the effect of
    /// `--setting-sources` on flag settings is unverified, so both conflict.
    fn ancestor_exclusion(&self, globs: &[String]) -> Option<AncestorExclusion> {
        let settings = serde_json::json!({ "claudeMdExcludes": globs });
        Some(AncestorExclusion {
            prepend_args: vec!["--settings".into(), settings.to_string()],
            conflicting_flags: vec!["--settings".into(), "--setting-sources".into()],
        })
    }

    /// One `--settings` only (PROBE 3e: a second replaces the first): fold the hosted
    /// `claudeMdExcludes` into the provenance settings `command()` already set.
    fn apply_prepend(
        &self,
        args: &mut Vec<String>,
        prepend: Vec<String>,
    ) -> Result<(), RhandError> {
        if let [flag, value] = prepend.as_slice() {
            if flag == "--settings" && provenance::merge_into_settings(args, value)? {
                return Ok(());
            }
        }
        args.splice(0..0, prepend);
        Ok(())
    }

    fn validate_extra_args(&self, perms: Perms, extra_args: &[String]) -> Result<(), Failure> {
        if perms == Perms::ReadOnly {
            read_only_args(extra_args)?;
        }
        Ok(())
    }

    /// Refuse flags that break provenance or read-only MCP isolation, after hosted checks
    /// (which keep `host_settings_conflict` for `--settings`) and before spawn.
    fn preflight(&self, req: &RunRequest) -> Result<(), Failure> {
        self.validate_extra_args(req.perms, &req.extra_args)?;
        validate_resume(req)?;
        provenance::refuse_conflicts(&req.extra_args)?;
        if req.perms == Perms::ReadOnly
            && !req.allow_mcp
            && req.extra_args.iter().any(|arg| {
                arg == "--mcp-config"
                    || arg.starts_with("--mcp-config=")
                    || arg == "--agents"
                    || arg.starts_with("--agents=")
            })
        {
            let mut failure = Failure::new(
                FailureClass::InvalidRequest,
                "Claude read-only cannot verify MCP isolation with native --mcp-config or --agents. Remove --mcp-config and --agents from native arguments. If the task needs them, stop and ask whoever can grant access. Do not bypass this refusal with broader permissions or a different tool. --allow-mcp requires explicit authority and does not isolate MCP.",
                "adapter",
            );
            failure.native_code = Some("read_only_mcp".into());
            return Err(failure);
        }
        Ok(())
    }

    fn parser(&self, req: &RunRequest) -> Box<dyn StreamParser> {
        Box::new(ClaudeParser::new(req.require_billing).with_strict_model(req))
    }

    fn sessions(&self) -> Option<Box<dyn SessionReader>> {
        Some(Box::new(ClaudeSessions::from_env()))
    }

    /// Mailbox (DESIGN §2.2): steer is native (queued frames), restart is `interrupt`.
    fn held_caps(&self) -> Option<HeldCaps> {
        Some(HeldCaps {
            steer: Support::Supported,
            restart: Support::Supported,
        })
    }

    /// Pure (DESIGN §3.1 step 1): `command()` plus the stream-json input flags, stdin left
    /// open for the session's frames. A leading-`/` prompt is refused here, before spawn.
    fn held_command(
        &self,
        req: &RunRequest,
        ctx: &LaunchContext,
    ) -> Result<CommandSpec, RhandError> {
        held::refuse_slash("the prompt", &req.prompt)?;
        let mut spec = self.command(req, ctx)?;
        // Read-only command translation already validates the entire list.
        let passthrough: &[String] = if req.perms == Perms::ReadOnly {
            &[]
        } else {
            &req.extra_args
        };
        spec.args = held::held_args(spec.args, passthrough)?;
        spec.stdin = None;
        Ok(spec)
    }

    /// Stage 2 (DESIGN §3.1 step 3), called only after the hosted checks. Claude's billing
    /// evidence arrives in `init` and is checked by the wrapped parser's existing abort path,
    /// so this factory reads no files.
    fn held_session(
        &self,
        req: &RunRequest,
        _ctx: &LaunchContext,
    ) -> Result<Box<dyn HeldSession>, RhandError> {
        validate_resume(req).map_err(|failure| RhandError::Unsupported(failure.message))?;
        held::refuse_slash("the prompt", &req.prompt)?;
        let parser = ClaudeParser::new(req.require_billing).with_strict_model(req);
        Ok(Box::new(ClaudeHeld::new(
            parser,
            req.prompt.clone(),
            held::fresh_uuid(),
        )))
    }

    fn held_receipts(&self, dir: WireDir, line: &str) -> Vec<Receipt> {
        held::receipts_of(dir, line)
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn resume_ids_are_validated_before_launch() {
        let mut request = req();
        for id in ["", " ", "\t", "\u{2003}", "--latest", "bad\nid"] {
            request.resume = Some(id.into());
            let failure = Claude.preflight(&request).expect_err(id);
            assert_eq!(failure.class, FailureClass::InvalidRequest, "{id:?}");
            assert_eq!(failure.native_code.as_deref(), Some("invalid_resume_id"));
            assert!(Claude.command(&request, &ctx()).is_err(), "{id:?}");
            assert!(Claude.held_command(&request, &ctx()).is_err(), "{id:?}");
            assert!(Claude.held_session(&request, &ctx()).is_err(), "{id:?}");
        }
    }
    use super::*;
    use std::path::PathBuf;

    fn ctx() -> LaunchContext {
        LaunchContext {
            binary: PathBuf::from("/usr/bin/claude"),
            run_dir: PathBuf::from("/runs/r1"),
        }
    }

    fn stable_argv(req: &RunRequest) -> Vec<String> {
        let spec = if req.mailbox {
            Claude.held_command(req, &ctx())
        } else {
            Claude.command(req, &ctx())
        }
        .unwrap();
        let id = spec
            .args
            .iter()
            .find_map(|a| a.strip_prefix("--session-id="))
            .unwrap_or(SID)
            .to_owned();
        spec.args.into_iter().map(|a| a.replace(&id, SID)).collect()
    }

    const SID: &str = "3073442a-e09d-453a-b9e8-685fbdcfbf24";

    /// Every `--settings` value in `args`, parsed.
    fn settings_of(args: &[String]) -> Vec<serde_json::Value> {
        args.windows(2)
            .filter(|w| w[0] == "--settings")
            .map(|w| serde_json::from_str(&w[1]).unwrap())
            .collect()
    }

    fn stamp_of(v: &serde_json::Value) -> &str {
        v["hooks"]["Stop"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
    }

    fn req() -> RunRequest {
        RunRequest {
            prompt: "hi".into(),
            harness: "claude".into(),
            ..Default::default()
        }
    }

    #[test]
    fn minimal_command_uses_stdin_and_stream_json() {
        let spec = Claude.command(&req(), &ctx()).unwrap();
        assert_eq!(spec.program, PathBuf::from("/usr/bin/claude"));
        assert_eq!(
            spec.args[..4],
            ["-p", "--output-format", "stream-json", "--verbose"]
        );
        // Then only the provenance pair: a minted --session-id and one --settings.
        assert!(spec.args[4].starts_with("--session-id="));
        assert_eq!(spec.args[5], "--settings");
        assert_eq!(spec.args.len(), 7);
        assert_eq!(spec.stdin.as_deref(), Some("hi"));
        assert!(spec.files.is_empty());
    }

    #[test]
    fn full_command_maps_every_field() {
        let mut r = req();
        r.model = Some("haiku".into());
        r.effort = Some("low".into());
        r.perms = Perms::WorkspaceWrite;
        r.persona = Some(Persona {
            name: "terse".into(),
            system_prompt: "Be terse.".into(),
            source: None,
        });
        r.output_schema = Some(serde_json::json!({"type":"object"}));
        r.resume = Some(SID.into());
        r.extra_args = vec!["--add-dir".into(), "/x".into()];
        r.cwd = Some(PathBuf::from("/work"));
        let spec = Claude.command(&r, &ctx()).unwrap();
        let a = spec.args.join(" ");
        assert!(a.contains("--model=haiku"));
        assert!(a.contains("--effort=low"));
        assert!(a.contains("--permission-mode acceptEdits"));
        assert!(a.contains("--append-system-prompt-file /runs/r1/claude-persona.md"));
        assert!(a.contains(r#"--json-schema {"type":"object"}"#));
        assert!(a.contains(&format!("--resume={SID}")));
        assert!(a.ends_with("--add-dir /x"));
        assert_eq!(
            spec.files,
            vec![(
                PathBuf::from("/runs/r1/claude-persona.md"),
                "Be terse.".to_string()
            )]
        );
        assert_eq!(spec.cwd, Some(PathBuf::from("/work")));
    }

    #[test]
    fn perms_map_to_native_flags() {
        let flags = |p: Perms| {
            let mut r = req();
            r.perms = p;
            let args = Claude.command(&r, &ctx()).unwrap().args;
            let own = |a: &String| {
                a.starts_with("--session-id=") || a == "--settings" || a.starts_with('{')
            };
            args[4..]
                .iter()
                .filter(|a| !own(a))
                .cloned()
                .collect::<Vec<_>>()
                .join(" ")
        };
        assert_eq!(flags(Perms::Native), "");
        assert_eq!(
            flags(Perms::ReadOnly),
            "--permission-mode plan --tools=Bash,Read,Glob,Grep --strict-mcp-config --mcp-config"
        );
        assert_eq!(
            flags(Perms::WorkspaceWrite),
            "--permission-mode acceptEdits"
        );
        assert_eq!(flags(Perms::Yolo), "--dangerously-skip-permissions");
    }

    #[test]
    fn resumed_read_only_limits_tools() {
        let mut r = req();
        r.perms = Perms::ReadOnly;
        r.resume = Some(SID.into());
        let args = Claude.command(&r, &ctx()).unwrap().args;
        assert!(args.contains(&format!("--resume={SID}")));
        assert!(args.iter().any(|arg| arg == "--tools=Bash,Read,Glob,Grep"));
    }

    #[test]
    fn held_read_only_limits_tools() {
        let mut r = req();
        r.perms = Perms::ReadOnly;
        let args = Claude.held_command(&r, &ctx()).unwrap().args;
        assert!(args.iter().any(|arg| arg == "--replay-user-messages"));
        assert!(args.iter().any(|arg| arg == "--tools=Bash,Read,Glob,Grep"));
    }

    #[test]
    fn read_only_preserves_the_saved_argument_forms() {
        for (passed, tools, tail) in [
            (&[][..], "--tools=Bash,Read,Glob,Grep", &[][..]),
            (
                &[
                    "--restricted",
                    "--tools",
                    "Read,Glob,Grep",
                    "--max-budget-usd",
                    "12",
                ],
                "--tools=Read,Glob,Grep",
                &["--restricted", "--max-budget-usd", "12"],
            ),
            (
                &[
                    "--safe-mode",
                    "--tools",
                    "",
                    "--disable-slash-commands",
                    "--setting-sources",
                    "",
                    "--system-prompt",
                    "Sample instructions.",
                ],
                "--tools=",
                &[
                    "--safe-mode",
                    "--disable-slash-commands",
                    "--setting-sources",
                    "",
                    "--system-prompt",
                    "Sample instructions.",
                ],
            ),
            (
                &["--max-budget-usd", "1.25", "--tools", "Grep,Bash"],
                "--tools=Grep,Bash",
                &["--max-budget-usd", "1.25"],
            ),
        ] {
            let mut r = req();
            r.perms = Perms::ReadOnly;
            for allow_mcp in [false, true] {
                r.allow_mcp = allow_mcp;
                for resume in [None, Some(SID.into())] {
                    r.resume = resume;
                    for mailbox in [false, true] {
                        r.mailbox = mailbox;
                        r.extra_args.clear();
                        let mut expected = stable_argv(&r);
                        *expected
                            .iter_mut()
                            .find(|a| *a == "--tools=Bash,Read,Glob,Grep")
                            .unwrap() = tools.into();
                        expected.extend(tail.iter().map(|a| (*a).into()));
                        r.extra_args = passed.iter().map(|a| (*a).into()).collect();
                        Claude.preflight(&r).unwrap();
                        assert_eq!(stable_argv(&r), expected, "{passed:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn read_only_refuses_other_arguments_and_drops_all_passthrough() {
        for (passed, refused) in [
            (&["--not-a-real-option"][..], "--not-a-real-option"),
            (&["made-up-word", "--not-a-real-option"], "made-up-word"),
            (&["-x"], "-x"),
            (&["--permission-mode", "plan"], "--permission-mode"),
            (
                &["--dangerously-skip-permissions"],
                "--dangerously-skip-permissions",
            ),
            (&["--mcp-config", "synthetic.json"], "--mcp-config"),
            (&["--mcp-config=synthetic.json"], "--mcp-config"),
            (&["--agents", "{}"], "--agents"),
            (&["--agents={}"], "--agents"),
            (&["--strict-mcp-config"], "--strict-mcp-config"),
            (&["--allowedTools", "Read"], "--allowedTools"),
            (&["--settings", "{}"], "--settings"),
            (&["--input-format", "stream-json"], "--input-format"),
            (&["--tools=Read"], "--tools"),
            (&["--tools"], "--tools"),
            (&["--tools", "--safe-mode"], "--tools"),
            (&["--tools", "Write"], "--tools"),
            (&["--tools", "Read, Grep"], "--tools"),
            (&["--tools", "Read,,Grep"], "--tools"),
            (&["--tools", "Read", "Grep"], "Grep"),
            (&["--tools", "Read", "--tools", "Grep"], "--tools"),
            (&["--max-budget-usd"], "--max-budget-usd"),
            (&["--max-budget-usd", ""], "--max-budget-usd"),
            (&["--max-budget-usd", "0.00"], "--max-budget-usd"),
            (&["--max-budget-usd", "+2"], "--max-budget-usd"),
            (&["--max-budget-usd", "-2"], "--max-budget-usd"),
            (&["--max-budget-usd", "2e3"], "--max-budget-usd"),
            (&["--max-budget-usd", "1.2.3"], "--max-budget-usd"),
            (&["--max-budget-usd", " 12"], "--max-budget-usd"),
            (&["--system-prompt"], "--system-prompt"),
            (&["--system-prompt", ""], "--system-prompt"),
            (&["--system-prompt", "-prompt-body"], "--system-prompt"),
            (&["--system-prompt=prompt-body"], "--system-prompt"),
            (&["--setting-sources"], "--setting-sources"),
            (&["--setting-sources", "user"], "--setting-sources"),
            (&["--setting-sources", ""], "--setting-sources"),
            (
                &["--tools", "Bash", "--setting-sources", ""],
                "--setting-sources",
            ),
            (&["--restricted"], "--restricted"),
            (&["--safe-mode", "--tools", "Bash,Read"], "--safe-mode"),
            (&["--disable-slash-commands", "unexpected"], "unexpected"),
            (
                &["--safe-mode", "--safe-mode", "--tools", ""],
                "--safe-mode",
            ),
            (
                &[
                    "--system-prompt",
                    "prompt-body",
                    "--system-prompt",
                    "another-body",
                ],
                "--system-prompt",
            ),
        ] {
            let mut r = req();
            r.perms = Perms::ReadOnly;
            for allow_mcp in [false, true] {
                r.allow_mcp = allow_mcp;
                for resume in [None, Some(SID.into())] {
                    r.resume = resume;
                    for mailbox in [false, true] {
                        r.mailbox = mailbox;
                        r.extra_args.clear();
                        let fallback = stable_argv(&r);
                        r.extra_args = passed.iter().map(|a| (*a).into()).collect();
                        let failure = Claude.preflight(&r).expect_err(refused);
                        assert_eq!(failure.class, FailureClass::InvalidRequest);
                        assert_eq!(failure.native_code.as_deref(), Some("read_only_args"));
                        let (reason, allowed) =
                            failure.message.split_once("Allowed forms").unwrap();
                        assert!(reason.contains(refused), "{failure:?}");
                        if refused == "made-up-word" {
                            assert!(!reason.contains("--not-a-real-option"), "{failure:?}");
                        }
                        assert!(!failure.message.contains("prompt-body"), "{failure:?}");
                        assert!(allowed.contains("Bash,Read,Glob,Grep"));
                        assert_eq!(stable_argv(&r), fallback, "{passed:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn read_only_excludes_all_configured_mcp_servers() {
        assert!(Claude.isolates_mcp());
        let mut r = req();
        r.perms = Perms::ReadOnly;
        let args = Claude.command(&r, &ctx()).unwrap().args;
        assert!(args.iter().any(|a| a == "--strict-mcp-config"));
        assert!(args
            .windows(2)
            .any(|a| a == ["--mcp-config", "{\"mcpServers\":{}}"]));
    }

    #[test]
    fn read_only_mcp_opt_in_omits_strict_empty_configuration() {
        let mut r = req();
        r.perms = Perms::ReadOnly;
        r.allow_mcp = true;
        Claude.preflight(&r).unwrap();
        let args = Claude.command(&r, &ctx()).unwrap().args;
        assert!(!args.iter().any(|a| a == "--strict-mcp-config"));
        assert!(!args.iter().any(|a| a == "{\"mcpServers\":{}}"));
        assert!(args.iter().any(|a| a == "--tools=Bash,Read,Glob,Grep"));
    }

    #[test]
    fn other_permissions_keep_native_passthrough() {
        let mut r = req();
        r.extra_args = vec!["--max-turns".into(), "2".into()];
        for perms in [Perms::Native, Perms::WorkspaceWrite, Perms::Yolo] {
            r.perms = perms;
            Claude.preflight(&r).unwrap();
            assert!(Claude
                .command(&r, &ctx())
                .unwrap()
                .args
                .ends_with(&r.extra_args));
        }
    }

    #[test]
    fn flag_like_or_control_values_are_rejected() {
        for bad in ["-x", "--evil=1", "a\nb", "a\rb", "a\0b"] {
            let mut r = req();
            r.model = Some(bad.into());
            assert!(
                matches!(Claude.command(&r, &ctx()), Err(RhandError::Unsupported(m)) if m.contains("not a safe argument")),
                "model {bad:?}"
            );
            let mut r = req();
            r.resume = Some(bad.into());
            assert!(Claude.command(&r, &ctx()).is_err(), "resume {bad:?}");
        }
    }

    #[test]
    fn unknown_effort_is_unsupported_and_names_levels() {
        let mut r = req();
        r.effort = Some("turbo".into());
        let err = Claude.command(&r, &ctx()).unwrap_err().to_string();
        assert!(
            err.contains("unsupported") && err.contains("low, medium, high, xhigh, max"),
            "{err}"
        );
    }

    #[test]
    fn manifest_is_consistent() {
        let m = Claude.manifest();
        assert_eq!(m.id, "claude");
        assert_eq!(m.binary_env, "RHAND_CLAUDE_BIN");
        assert!(m
            .billing_sensitive_env
            .contains(&"ANTHROPIC_API_KEY".to_string()));
    }

    #[test]
    fn home_facts_match_the_pinned_binary() {
        let h = Claude.home().expect("claude declares locators");
        let loc = |kind: LocatorKind, under_home: &str| {
            h.locators
                .iter()
                .find(|l| l.kind == kind && l.under_home == under_home)
                .unwrap_or_else(|| panic!("no {kind:?} locator at {under_home}"))
        };
        let cfg = loc(LocatorKind::Config, ".claude");
        assert_eq!(
            (cfg.env[0].var.as_str(), cfg.env[0].under.as_str()),
            ("CLAUDE_CONFIG_DIR", "")
        );
        assert_eq!(cfg.depth, 3);
        let auth = loc(LocatorKind::AuthFile, ".claude/.credentials.json");
        assert_eq!(auth.env[0].under, ".credentials.json");
        assert_eq!(auth.depth, 0);
        let profile = loc(LocatorKind::Config, ".config/anthropic");
        let vars: Vec<_> = profile.env.iter().map(|e| e.var.as_str()).collect();
        assert_eq!(vars, ["ANTHROPIC_CONFIG_DIR", "XDG_CONFIG_HOME"]);
        assert_eq!(profile.env[1].under, "anthropic");
        assert!(!h.preflight);
        assert_eq!(h.login_args, Some(vec!["auth".into(), "login".into()]));
        assert_eq!(h.status_args, ["auth", "status", "--json"]);
        let anc = h.ancestors.expect("claude walks every ancestor");
        assert!(!anc.from_git_root);
        assert!(anc.files.contains(&".claude/**".to_string()));
    }

    #[test]
    fn ancestor_exclusion_is_a_settings_json_prepend() {
        let globs = vec![
            "/export/u/CLAUDE.md".to_string(),
            "/export/u/.claude/**".to_string(),
        ];
        let ex = Claude
            .ancestor_exclusion(&globs)
            .expect("claude has a native exclude");
        assert_eq!(ex.prepend_args.len(), 2);
        assert_eq!(ex.prepend_args[0], "--settings");
        let v: serde_json::Value = serde_json::from_str(&ex.prepend_args[1]).unwrap();
        assert_eq!(v, serde_json::json!({ "claudeMdExcludes": globs }));
        assert_eq!(ex.conflicting_flags, ["--settings", "--setting-sources"]);
    }

    #[test]
    fn fresh_run_stamps_its_own_minted_session_id() {
        let a = Claude.command(&req(), &ctx()).unwrap().args;
        let ids: Vec<_> = a
            .iter()
            .filter_map(|x| x.strip_prefix("--session-id="))
            .collect();
        assert_eq!(ids.len(), 1, "{a:?}");
        assert!(held::is_uuid_shaped(ids[0]));
        let s = settings_of(&a);
        assert_eq!(s.len(), 1, "exactly one --settings: {a:?}");
        assert_eq!(s[0]["hooks"]["Stop"][0]["matcher"], "*");
        assert_eq!(
            stamp_of(&s[0]),
            format!("true # rhand-provenance v1 origin=rhand session={}", ids[0])
        );
        // Each run mints its own id.
        let b = Claude.command(&req(), &ctx()).unwrap().args;
        assert_ne!(a[4], b[4]);
    }

    #[test]
    fn resume_stamps_the_resume_id_and_mints_none() {
        let mut r = req();
        r.resume = Some(SID.into());
        let a = Claude.command(&r, &ctx()).unwrap().args;
        assert!(a.contains(&format!("--resume={SID}")));
        assert!(!a.iter().any(|x| x.starts_with("--session-id")), "{a:?}");
        let s = settings_of(&a);
        assert_eq!(s.len(), 1);
        assert_eq!(
            stamp_of(&s[0]),
            format!("true # rhand-provenance v1 origin=rhand session={SID}")
        );
    }

    #[test]
    fn resume_by_title_or_prefix_is_refused() {
        for bad in ["my-session", "3073442a", "abc def"] {
            let mut r = req();
            r.resume = Some(bad.into());
            let e = Claude.command(&r, &ctx()).unwrap_err().to_string();
            assert!(e.contains("not a session UUID"), "{bad:?}: {e}");
        }
    }

    #[test]
    fn hosted_excludes_merge_into_the_single_settings() {
        let globs = vec!["/export/u/CLAUDE.md".to_string()];
        let mut args = Claude.command(&req(), &ctx()).unwrap().args;
        let id = args[4].strip_prefix("--session-id=").unwrap().to_string();
        let ex = Claude.ancestor_exclusion(&globs).unwrap();
        Claude.apply_prepend(&mut args, ex.prepend_args).unwrap();
        let s = settings_of(&args);
        assert_eq!(
            s.len(),
            1,
            "a second --settings would replace the first: {args:?}"
        );
        assert_eq!(s[0]["claudeMdExcludes"], serde_json::json!(globs));
        assert!(stamp_of(&s[0]).ends_with(&format!("session={id}")));
        assert_eq!(
            args[..4],
            ["-p", "--output-format", "stream-json", "--verbose"]
        );
    }

    #[test]
    fn held_command_is_stamped_the_same_way() {
        let spec = Claude.held_command(&req(), &ctx()).unwrap();
        let id = spec
            .args
            .iter()
            .find_map(|x| x.strip_prefix("--session-id="))
            .expect("held run mints a session id");
        let s = settings_of(&spec.args);
        assert_eq!(s.len(), 1);
        assert!(stamp_of(&s[0]).ends_with(&format!("session={id}")));
        assert!(spec.args.contains(&"--input-format".to_string()));
    }

    #[test]
    fn preflight_refuses_flags_that_break_the_stamp() {
        for flag in [
            "--settings",
            "--session-id",
            "--fork-session",
            "--resume",
            "--continue",
        ] {
            let mut r = req();
            r.extra_args = vec![flag.into()];
            let f = Claude.preflight(&r).expect_err(flag);
            assert_eq!(
                f.native_code.as_deref(),
                Some(provenance::PROVENANCE_CONFLICT)
            );
        }
        let mut r = req();
        r.extra_args = vec!["--setting-sources=project".into()];
        assert!(Claude.preflight(&r).is_ok());
    }

    #[test]
    fn env_scrub_reports_routing_and_strips_parent_identity() {
        let m = Claude.manifest();
        for k in [
            "ANTHROPIC_MODEL",
            "ANTHROPIC_DEFAULT_OPUS_MODEL",
            "CLAUDE_CODE_SUBAGENT_MODEL",
            "CLAUDE_CODE_USE_FOUNDRY",
        ] {
            assert!(
                m.billing_sensitive_env.iter().any(|x| x == k),
                "{k} must be reported"
            );
        }
        let spec = Claude.command(&req(), &ctx()).unwrap();
        for k in [
            "CLAUDECODE",
            "CLAUDE_CODE_ENTRYPOINT",
            "CLAUDE_CODE_SESSION_ID",
        ] {
            assert!(
                spec.env_unset.iter().any(|x| x == k),
                "{k} must be stripped"
            );
        }
        // Routing vars are reported, never stripped (routes set them on purpose).
        assert!(!spec
            .env_unset
            .iter()
            .any(|k| MODEL_ROUTING_ENV.contains(&k.as_str())));
        assert!(!spec
            .env_unset
            .iter()
            .any(|k| PROVIDER_ENV.contains(&k.as_str())));
    }

    #[test]
    fn allow_web_adds_allowed_tools_and_refuses_read_only() {
        let base = Claude.command(&req(), &ctx()).unwrap();
        assert!(!base.args.iter().any(|a| a == "--allowedTools"));

        for perms in [Perms::Native, Perms::WorkspaceWrite, Perms::Yolo] {
            let mut r = req();
            r.perms = perms;
            r.allow_web = true;
            for spec in [
                Claude.command(&r, &ctx()).unwrap(),
                Claude.held_command(&r, &ctx()).unwrap(),
            ] {
                let idx = spec
                    .args
                    .iter()
                    .position(|a| a == "--allowedTools")
                    .expect("missing --allowedTools");
                assert_eq!(
                    &spec.args[idx..idx + 3],
                    ["--allowedTools", "WebSearch", "WebFetch"],
                    "perms={perms:?}"
                );
            }
        }

        let mut ro = req();
        ro.perms = Perms::ReadOnly;
        ro.allow_web = true;
        for err in [
            Claude.command(&ro, &ctx()).unwrap_err(),
            Claude.held_command(&ro, &ctx()).unwrap_err(),
        ] {
            assert!(
                matches!(err, RhandError::Unsupported(ref m) if m.contains("read-only") && m.contains(READ_ONLY_TOOLS)),
                "{err:?}"
            );
        }
    }
}

#[cfg(test)]
mod billing_tests {
    use super::*;

    #[test]
    fn billing_from_native_evidence() {
        // Evidence strings exactly as tests/replay.rs fixtures produce them.
        assert_eq!(
            billing_of("apiKeySource: none", &[]),
            Some(Billing::Subscription)
        );
        assert_eq!(
            billing_of("apiKeySource: ANTHROPIC_API_KEY", &[]),
            Some(Billing::Payg)
        );
        // Coding-plan route (token + base url): the route's declaration must stand.
        let k = vec![
            "ANTHROPIC_AUTH_TOKEN".to_string(),
            "ANTHROPIC_BASE_URL".to_string(),
        ];
        assert_eq!(billing_of("apiKeySource: none", &k), None);
        assert_eq!(
            billing_of(
                "apiKeySource: none",
                &["CLAUDE_CODE_USE_FOUNDRY".to_string()]
            ),
            None
        );
        assert_eq!(billing_of("apiKeySource: /login managed key", &[]), None);
        assert_eq!(billing_of("something else", &[]), None);
    }
}
