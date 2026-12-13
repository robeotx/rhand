//! rhand harness adapter for the Cursor CLI agent (`cursor-agent -p --output-format stream-json`).
//! DOC-DERIVED ONLY: the binary was not installed when this was written, so no capability is
//! `Supported`. Fixtures:
//! fixtures/cursor/ (all `synthetic-`). Layout: lib.rs (Harness + command), parse.rs (parser).
//! No SessionReader: docs say transcripts persist to disk but give no file format.

use rhand_core::*;

pub mod parse;

pub use parse::CursorParser;

/// Ambient env that selects the auth path. `CURSOR_API_KEY` (documented) authenticates the
/// CLI with an API key instead of the browser login (`apiKeySource: env` vs `login`).
pub const BILLING_SENSITIVE_ENV: &[&str] = &["CURSOR_API_KEY"];

pub struct Cursor;

/// Billing from cursor-agent's `apiKeySource`: `login` = the Cursor subscription,
/// `env`/`flag` = a metered API key.
pub fn billing_of(evidence: &str, _child_env_keys: &[String]) -> Option<Billing> {
    match evidence.strip_prefix("apiKeySource: ")?.trim() {
        "login" => Some(Billing::Subscription),
        "env" | "flag" => Some(Billing::Payg),
        _ => None,
    }
}

/// Added to every cursor run: the prompt is a positional argument.
pub const PROMPT_ARGV_WARNING: &str =
    "prompt passed via argv (visible in process listings): cursor-agent has no documented stdin or file prompt channel";

/// Reject a value the native CLI could read as a flag, or that smuggles a control
/// character into argv (ids and models may come from untrusted text).
pub fn argv_value<'a>(what: &str, v: &'a str) -> Result<&'a str, RhandError> {
    if v.starts_with('-') || v.contains(['\0', '\r', '\n']) {
        return Err(RhandError::Unsupported(format!(
            "cursor {what} {v:?} is not a safe argument (it starts with '-' or contains NUL/CR/LF); pass a plain value"
        )));
    }
    Ok(v)
}

fn validate_resume(req: &RunRequest) -> Result<(), Failure> {
    if let Some(id) = &req.resume {
        if id.trim().is_empty() || argv_value("resume id", id).is_err() {
            let mut failure = Failure::new(
                FailureClass::InvalidRequest,
                format!("cursor resume id {id:?} is invalid; pass a nonempty native session id, without flag syntax or NUL/CR/LF, or omit --resume to start a fresh session"),
                "adapter",
            );
            failure.native_code = Some("invalid_resume_id".into());
            return Err(failure);
        }
    }
    Ok(())
}

impl Harness for Cursor {
    fn billing_from_evidence(&self, evidence: &str, child_env_keys: &[String]) -> Option<Billing> {
        billing_of(evidence, child_env_keys)
    }

    fn manifest(&self) -> HarnessManifest {
        use Support::*;
        HarnessManifest {
            id: "cursor".into(),
            display_name: "Cursor CLI agent".into(),
            // The installer (https://cursor.com/install) symlinks BOTH `agent` (primary, used
            // throughout the docs) and `cursor-agent` (labelled "legacy"); `agent` is too
            // generic a name to resolve safely from PATH. Override with RHAND_CURSOR_BIN.
            default_binary: "cursor-agent".into(),
            binary_env: "RHAND_CURSOR_BIN".into(),
            efforts: vec![],
            billing_sensitive_env: BILLING_SENSITIVE_ENV
                .iter()
                .map(|s| s.to_string())
                .collect(),
            // Doc-derived, never run live: everything the adapter attempts is Unverified;
            // `Unsupported` marks asks it refuses with an explanatory error.
            capabilities: Capabilities {
                streaming_events: Unverified,
                resume: Unverified,
                output_schema: Unsupported,
                persona: Unsupported,
                effort: Unsupported,
                perms_read_only: Unverified,
                perms_workspace_write: Unsupported,
                perms_yolo: Unverified,
                usage: Unverified,
                served_model: Unverified,
                billing_evidence: Unverified,
                session_reader: Unsupported,
            },
            version_args: vec!["--version".into()],
        }
    }

    fn preflight(&self, req: &RunRequest) -> Result<(), Failure> {
        validate_resume(req)
    }

    fn command(&self, req: &RunRequest, ctx: &LaunchContext) -> Result<CommandSpec, RhandError> {
        validate_resume(req).map_err(|failure| RhandError::Unsupported(failure.message))?;
        let mut args: Vec<String> = ["-p", "--output-format", "stream-json"]
            .iter()
            .map(|s| s.to_string())
            .collect();

        if req.allow_web {
            return Err(RhandError::Unsupported(
                "cursor has no verified native web switch in rhand; drop --allow-web, pass native flags via `--` if your cursor-agent binary supports them, or use -H claude / -H codex for --allow-web".into(),
            ));
        }
        if req.effort.is_some() {
            return Err(RhandError::Unsupported(
                "cursor has no effort flag; pick a model variant with --model (see `cursor-agent models`), or use -H claude / -H codex for --effort".into(),
            ));
        }
        if req.persona.is_some() {
            return Err(RhandError::Unsupported(
                "cursor has no system-prompt flag; put the instructions in the prompt, in AGENTS.md / .cursor/rules of the workspace, or use -H claude for personas".into(),
            ));
        }
        if req.output_schema.is_some() {
            return Err(RhandError::Unsupported(
                "cursor has no structured-output schema flag; describe the schema in the prompt and validate the answer, or use -H claude / -H codex for --schema".into(),
            ));
        }
        if let Some(model) = &req.model {
            args.push("--model".into());
            args.push(argv_value("model", model)?.to_string());
        }
        match req.perms {
            Perms::Native => {}
            // Documented as exploring code "without making changes"; enforcement unverified.
            Perms::ReadOnly => args.extend(["--mode".into(), "ask".into()]),
            Perms::WorkspaceWrite => {
                return Err(RhandError::Unsupported(
                    "cursor has no workspace-write posture in print mode; use --perms read-only (--mode ask) or --perms yolo (--force), or pass native flags such as `--sandbox enabled --force` via extra args".into(),
                ))
            }
            Perms::Yolo => args.push("--force".into()),
        }
        if let Some(id) = &req.resume {
            args.push("--resume".into());
            args.push(argv_value("resume id", id)?.to_string());
        }
        args.extend(req.extra_args.iter().cloned());

        // The documented prompt path is a trailing positional argument; stdin is not
        // documented as a prompt source (a changelog entry fixed -p blocking on an open
        // stdin pipe), so the prompt goes on argv and stdin stays unused.
        if req.prompt.starts_with('-') {
            return Err(RhandError::Unsupported(
                "cursor takes the prompt as a positional argument and `--` handling is undocumented, so a prompt starting with '-' is refused; start the prompt with a word".into(),
            ));
        }
        args.push(req.prompt.clone());

        Ok(CommandSpec {
            program: ctx.binary.clone(),
            args,
            stdin: None,
            env_set: req.env.clone(),
            env_unset: session_env::unset(),
            cwd: req.cwd.clone(),
            files: Vec::new(),
        })
    }

    fn parser(&self, req: &RunRequest) -> Box<dyn StreamParser> {
        Box::new(CursorParser::new(req))
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn resume_ids_are_validated_before_launch() {
        let mut request = req();
        for id in ["", " ", "\t", "\u{2003}", "--latest", "bad\nid"] {
            request.resume = Some(id.into());
            let failure = Cursor.preflight(&request).expect_err(id);
            assert_eq!(failure.class, FailureClass::InvalidRequest, "{id:?}");
            assert_eq!(failure.native_code.as_deref(), Some("invalid_resume_id"));
            assert!(Cursor.command(&request, &ctx()).is_err(), "{id:?}");
        }
        request.resume = Some("chat-1".into());
        Cursor.preflight(&request).unwrap();
        Cursor.command(&request, &ctx()).unwrap();
    }
    use super::*;
    use std::path::PathBuf;

    fn ctx() -> LaunchContext {
        LaunchContext {
            binary: PathBuf::from("/usr/bin/cursor-agent"),
            run_dir: PathBuf::from("/runs/r1"),
        }
    }

    fn req() -> RunRequest {
        RunRequest {
            prompt: "hi".into(),
            harness: "cursor".into(),
            ..Default::default()
        }
    }

    #[test]
    fn flag_like_or_control_values_are_rejected() {
        for bad in ["-x", "--evil=1", "a\nb", "a\rb", "a\0b"] {
            let mut r = req();
            r.model = Some(bad.into());
            assert!(
                matches!(Cursor.command(&r, &ctx()), Err(RhandError::Unsupported(m)) if m.contains("not a safe argument")),
                "model {bad:?}"
            );
            let mut r = req();
            r.resume = Some(bad.into());
            assert!(Cursor.command(&r, &ctx()).is_err(), "resume {bad:?}");
        }
    }

    #[test]
    fn every_run_warns_that_the_prompt_is_on_argv() {
        let out = Cursor.parser(&req()).finish(&ExitInfo::default());
        assert!(
            out.warnings.contains(&PROMPT_ARGV_WARNING.to_string()),
            "{:?}",
            out.warnings
        );
    }

    #[test]
    fn minimal_command_puts_prompt_last_on_argv() {
        let spec = Cursor.command(&req(), &ctx()).unwrap();
        assert_eq!(spec.program, PathBuf::from("/usr/bin/cursor-agent"));
        assert_eq!(
            spec.args,
            vec!["-p", "--output-format", "stream-json", "hi"]
        );
        assert_eq!(spec.stdin, None);
        assert!(spec.files.is_empty());
    }

    #[test]
    fn full_command_maps_every_supported_field() {
        let mut r = req();
        r.model = Some("auto".into());
        r.perms = Perms::Yolo;
        r.resume = Some("chat-1".into());
        r.extra_args = vec!["--trust".into()];
        r.cwd = Some(PathBuf::from("/work"));
        let spec = Cursor.command(&r, &ctx()).unwrap();
        assert_eq!(
            spec.args,
            vec![
                "-p",
                "--output-format",
                "stream-json",
                "--model",
                "auto",
                "--force",
                "--resume",
                "chat-1",
                "--trust",
                "hi"
            ]
        );
        assert_eq!(spec.cwd, Some(PathBuf::from("/work")));
    }

    #[test]
    fn read_only_maps_to_ask_mode_and_native_adds_nothing() {
        let mut r = req();
        r.perms = Perms::ReadOnly;
        assert!(Cursor
            .command(&r, &ctx())
            .unwrap()
            .args
            .join(" ")
            .contains("--mode ask"));
        let a = Cursor.command(&req(), &ctx()).unwrap().args.join(" ");
        assert!(!a.contains("--force") && !a.contains("--mode") && !a.contains("--sandbox"));
    }

    #[test]
    fn unsupported_asks_fail_loud_and_name_the_alternative() {
        let check = |f: &dyn Fn(&mut RunRequest), needle: &str| {
            let mut r = req();
            f(&mut r);
            let e = Cursor.command(&r, &ctx()).unwrap_err().to_string();
            assert!(e.contains("unsupported") && e.contains(needle), "{e}");
        };
        check(&|r| r.effort = Some("high".into()), "--model");
        check(
            &|r| r.output_schema = Some(serde_json::json!({})),
            "-H claude",
        );
        check(
            &|r| {
                r.persona = Some(Persona {
                    name: "p".into(),
                    system_prompt: "s".into(),
                    source: None,
                })
            },
            "AGENTS.md",
        );
        check(&|r| r.perms = Perms::WorkspaceWrite, "--perms yolo");
        check(&|r| r.prompt = "--force rm".into(), "start the prompt");
        check(&|r| r.allow_web = true, "cursor");
    }

    #[test]
    fn manifest_is_consistent_and_claims_nothing_supported() {
        let m = Cursor.manifest();
        assert_eq!(m.id, "cursor");
        assert_eq!(m.binary_env, "RHAND_CURSOR_BIN");
        assert_eq!(m.billing_sensitive_env, vec!["CURSOR_API_KEY"]);
        assert!(m.efforts.is_empty());
        let c = serde_json::to_value(&m.capabilities).unwrap();
        assert!(
            c.as_object().unwrap().values().all(|v| v != "supported"),
            "{c}"
        );
        assert!(Cursor.sessions().is_none());
    }
}

#[cfg(test)]
mod billing_tests {
    use super::*;

    #[test]
    fn billing_from_native_evidence() {
        assert_eq!(
            billing_of("apiKeySource: login", &[]),
            Some(Billing::Subscription)
        );
        assert_eq!(billing_of("apiKeySource: flag", &[]), Some(Billing::Payg));
        assert_eq!(billing_of("apiKeySource: env", &[]), Some(Billing::Payg));
        assert_eq!(billing_of("apiKeySource: ???", &[]), None);
    }
}
