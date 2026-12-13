//! rhand harness adapter for Gemini CLI (verified against gemini 0.42.0).
//! Layout: lib.rs (Harness impl + command), parse.rs (live StreamParser),
//! sessions.rs (SessionReader). Fixtures live in /fixtures/gemini/.
//! Native facts and capture provenance: fixtures/gemini/README.md.

use rhand_core::*;

pub mod parse;
pub mod sessions;

pub use parse::GeminiParser;
pub use sessions::GeminiSessions;

pub struct Gemini;

/// Ambient env that can silently move gemini off the user's OAuth login onto
/// API-key / Vertex billing. Reported by the supervisor, never hidden.
/// Every name below is read via `process.env` in the gemini-cli 0.42.0 bundle
/// (fixtures/gemini/README.md "Env scrub"). `GEMINI_MODEL` is model routing: reported,
/// never stripped. gemini exports no parent-session marker to its tools, so
/// `env_unset` stays empty.
pub const BILLING_SENSITIVE_ENV: &[&str] = &[
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "GOOGLE_GENAI_USE_GCA",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_PROJECT_ID",
    "GOOGLE_CLOUD_LOCATION",
    "GOOGLE_CLOUD_ACCESS_TOKEN",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_GEMINI_BASE_URL",
    "GOOGLE_VERTEX_BASE_URL",
    "GEMINI_DEFAULT_AUTH_TYPE",
    "GEMINI_CLI_CUSTOM_HEADERS",
    "GEMINI_CLI_USE_COMPUTE_ADC",
    "GEMINI_MODEL",
];

pub fn capabilities() -> Capabilities {
    use Support::*;
    Capabilities {
        // Event shapes are taken from the 0.42.0 bundle source and replay-tested,
        // but no live success stream was captured (account is ineligible, see
        // fixtures/gemini/README.md), so stream-level capabilities stay Unverified.
        streaming_events: Unverified,
        resume: Unverified,
        output_schema: Unsupported,
        persona: Unsupported,
        effort: Unsupported,
        perms_read_only: Unverified,
        perms_workspace_write: Unverified,
        perms_yolo: Unverified,
        usage: Unverified,
        served_model: Unverified,
        // The stream carries no auth/billing path field.
        billing_evidence: Unsupported,
        // Parsed against the real ~/.gemini/tmp store on the build machine.
        session_reader: Supported,
    }
}

/// Reject a value the native CLI could read as a flag, or that smuggles a control
/// character into argv (ids and models may come from untrusted text).
pub fn argv_value<'a>(what: &str, v: &'a str) -> Result<&'a str, RhandError> {
    if v.starts_with('-') || v.contains(['\0', '\r', '\n']) {
        return Err(RhandError::Unsupported(format!(
            "gemini {what} {v:?} is not a safe argument (it starts with '-' or contains NUL/CR/LF); pass a plain value"
        )));
    }
    Ok(v)
}

fn validate_resume(req: &RunRequest) -> Result<(), Failure> {
    if let Some(id) = &req.resume {
        if id.trim().is_empty() || argv_value("resume id", id).is_err() {
            let mut failure = Failure::new(
                FailureClass::InvalidRequest,
                format!("gemini resume id {id:?} is invalid; pass a nonempty native session id, without flag syntax or NUL/CR/LF, or omit --resume to start a fresh session"),
                "adapter",
            );
            failure.native_code = Some("invalid_resume_id".into());
            return Err(failure);
        }
    }
    Ok(())
}

impl Harness for Gemini {
    fn manifest(&self) -> HarnessManifest {
        HarnessManifest {
            id: "gemini".into(),
            display_name: "Gemini CLI".into(),
            default_binary: "gemini".into(),
            binary_env: "RHAND_GEMINI_BIN".into(),
            efforts: Vec::new(),
            billing_sensitive_env: BILLING_SENSITIVE_ENV
                .iter()
                .map(|s| s.to_string())
                .collect(),
            capabilities: capabilities(),
            version_args: vec!["--version".into()],
        }
    }

    fn preflight(&self, req: &RunRequest) -> Result<(), Failure> {
        validate_resume(req)
    }

    fn command(&self, req: &RunRequest, ctx: &LaunchContext) -> Result<CommandSpec, RhandError> {
        validate_resume(req).map_err(|failure| RhandError::Unsupported(failure.message))?;
        if req.allow_web {
            return Err(RhandError::Unsupported(
                "gemini CLI has no verified native web switch in rhand (and is retired in favor of agy); drop --allow-web, or use -H claude / -H codex for --allow-web".into(),
            ));
        }
        if req.effort.is_some() {
            return Err(RhandError::Unsupported(
                "gemini has no effort/reasoning flag. Drop -e/--effort, pick a model tier with -m \
                 (e.g. gemini-2.5-flash vs gemini-2.5-pro), or use a harness with effort (codex, claude)."
                    .into(),
            ));
        }
        if req.output_schema.is_some() {
            return Err(RhandError::Unsupported(
                "gemini CLI has no structured-output/JSON-schema flag. Drop --schema and describe the \
                 JSON shape in the prompt, or use codex (--output-schema) / claude."
                    .into(),
            ));
        }
        if req.persona.is_some() {
            return Err(RhandError::Unsupported(
                "gemini persona is unsupported: its only system-prompt channel (GEMINI_SYSTEM_MD) \
                 REPLACES the whole built-in system prompt (tools/safety instructions included). \
                 Put the persona text at the top of the prompt instead, or use claude (-a works there)."
                    .into(),
            ));
        }

        // `-p` is "Appended to input on stdin (if any)": stdin + "\n\n" + prompt.
        // An empty -p keeps headless mode and makes stdin the whole prompt.
        let mut args: Vec<String> = vec![
            "-p".into(),
            String::new(),
            "-o".into(),
            "stream-json".into(),
        ];
        if let Some(model) = &req.model {
            args.push("-m".into());
            args.push(argv_value("model", model)?.to_string());
        }
        match req.perms {
            Perms::Native => {}
            Perms::ReadOnly => args.extend(["--approval-mode".into(), "plan".into()]),
            Perms::WorkspaceWrite => args.extend(["--approval-mode".into(), "auto_edit".into()]),
            Perms::Yolo => args.extend(["--approval-mode".into(), "yolo".into()]),
        }
        if let Some(id) = &req.resume {
            // Accepts a full session UUID, "latest", or a 1-based index, scoped to
            // the project of the cwd the run starts in.
            args.push("--resume".into());
            args.push(argv_value("resume id", id)?.to_string());
        }
        args.extend(req.extra_args.iter().cloned());

        Ok(CommandSpec {
            program: ctx.binary.clone(),
            args,
            stdin: Some(req.prompt.clone()),
            env_set: req.env.clone(),
            env_unset: session_env::unset(),
            cwd: req.cwd.clone(),
            files: Vec::new(),
        })
    }

    fn parser(&self, _req: &RunRequest) -> Box<dyn StreamParser> {
        Box::new(GeminiParser::new())
    }

    /// ISO §1, §2.3 (gemini 0.42.0): `GEMINI_CLI_HOME` replaces the home dir, so state lives
    /// in `$GEMINI_CLI_HOME/.gemini`. Ancestor behavior is unverified (ISO §5).
    fn home(&self) -> Option<HarnessHome> {
        Some(HarnessHome {
            locators: vec![Locator {
                kind: LocatorKind::Config,
                env: vec![EnvPath {
                    var: "GEMINI_CLI_HOME".into(),
                    under: ".gemini".into(),
                }],
                under_home: ".gemini".into(),
                depth: 2,
            }],
            auth_env: vec![
                "GEMINI_API_KEY".into(),
                "GOOGLE_GENAI_USE_VERTEXAI".into(),
                "GOOGLE_GENAI_USE_GCA".into(),
            ],
            preflight: false,
            // No login subcommand: the bare interactive CLI offers the auth picker.
            login_args: Some(Vec::new()),
            status_args: Vec::new(),
            ancestors: None,
        })
    }

    fn sessions(&self) -> Option<Box<dyn SessionReader>> {
        GeminiSessions::default_root()
            .map(|r| Box::new(GeminiSessions::new(r)) as Box<dyn SessionReader>)
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn resume_ids_are_validated_before_launch() {
        let mut request = req("hello");
        for id in ["", " ", "\t", "\u{2003}", "--latest", "bad\nid"] {
            request.resume = Some(id.into());
            let failure = Gemini.preflight(&request).expect_err(id);
            assert_eq!(failure.class, FailureClass::InvalidRequest, "{id:?}");
            assert_eq!(failure.native_code.as_deref(), Some("invalid_resume_id"));
            assert!(Gemini.command(&request, &ctx()).is_err(), "{id:?}");
        }
        for id in ["latest", "3"] {
            request.resume = Some(id.into());
            Gemini.preflight(&request).unwrap();
            Gemini.command(&request, &ctx()).unwrap();
        }
    }
    use super::*;
    use std::path::PathBuf;

    fn ctx() -> LaunchContext {
        LaunchContext {
            binary: PathBuf::from("/usr/bin/gemini"),
            run_dir: PathBuf::from("/tmp/run"),
        }
    }

    fn req(prompt: &str) -> RunRequest {
        RunRequest {
            prompt: prompt.into(),
            harness: "gemini".into(),
            ..Default::default()
        }
    }

    #[test]
    fn native_command_passes_prompt_on_stdin_and_no_perm_flags() {
        let spec = Gemini.command(&req("hello"), &ctx()).unwrap();
        assert_eq!(spec.program, PathBuf::from("/usr/bin/gemini"));
        assert_eq!(spec.args, vec!["-p", "", "-o", "stream-json"]);
        assert_eq!(spec.stdin.as_deref(), Some("hello"));
        assert!(
            !spec.args.iter().any(|a| a == "hello"),
            "prompt must not be on argv"
        );
    }

    #[test]
    fn model_perms_resume_extra_args_map_to_native_flags() {
        let mut r = req("x");
        r.model = Some("gemini-2.5-flash-lite".into());
        r.resume = Some("cde6f8f0-a009-481b-8e10-6d5a86518ddc".into());
        r.extra_args = vec!["--skip-trust".into()];
        for (perms, mode) in [
            (Perms::ReadOnly, "plan"),
            (Perms::WorkspaceWrite, "auto_edit"),
            (Perms::Yolo, "yolo"),
        ] {
            r.perms = perms;
            let a = Gemini.command(&r, &ctx()).unwrap().args;
            assert_eq!(
                a,
                vec![
                    "-p",
                    "",
                    "-o",
                    "stream-json",
                    "-m",
                    "gemini-2.5-flash-lite",
                    "--approval-mode",
                    mode,
                    "--resume",
                    "cde6f8f0-a009-481b-8e10-6d5a86518ddc",
                    "--skip-trust"
                ]
            );
        }
    }

    #[test]
    fn unsupported_asks_fail_loud_and_name_alternative() {
        let mut r = req("x");
        r.effort = Some("high".into());
        let e = Gemini.command(&r, &ctx()).unwrap_err().to_string();
        assert!(e.starts_with("unsupported:") && e.contains("-m"), "{e}");

        let mut r = req("x");
        r.output_schema = Some(serde_json::json!({"type": "object"}));
        let e = Gemini.command(&r, &ctx()).unwrap_err().to_string();
        assert!(e.contains("codex"), "{e}");

        let mut r = req("x");
        r.persona = Some(Persona {
            name: "p".into(),
            system_prompt: "be terse".into(),
            source: None,
        });
        let e = Gemini.command(&r, &ctx()).unwrap_err().to_string();
        assert!(
            e.contains("GEMINI_SYSTEM_MD") && e.contains("prompt"),
            "{e}"
        );
    }

    #[test]
    fn flag_like_or_control_values_are_rejected() {
        for bad in ["-x", "--evil=1", "a\nb", "a\rb", "a\0b"] {
            let mut r = req("hi");
            r.model = Some(bad.into());
            assert!(
                matches!(Gemini.command(&r, &ctx()), Err(RhandError::Unsupported(m)) if m.contains("not a safe argument")),
                "model {bad:?}"
            );
            let mut r = req("hi");
            r.resume = Some(bad.into());
            assert!(Gemini.command(&r, &ctx()).is_err(), "resume {bad:?}");
        }
    }

    #[test]
    fn home_facts_are_unverified_for_ancestors_and_have_no_preflight() {
        let h = Gemini.home().expect("gemini declares its locator");
        assert_eq!(h.locators.len(), 1);
        let l = &h.locators[0];
        assert_eq!(
            (l.kind, l.under_home.as_str(), l.depth),
            (LocatorKind::Config, ".gemini", 2)
        );
        assert_eq!(
            (l.env[0].var.as_str(), l.env[0].under.as_str()),
            ("GEMINI_CLI_HOME", ".gemini")
        );
        assert!(!h.preflight && h.ancestors.is_none() && h.status_args.is_empty());
        assert_eq!(h.login_args, Some(vec![]), "no login subcommand: run bare");
        assert_eq!(
            h.auth_env,
            [
                "GEMINI_API_KEY",
                "GOOGLE_GENAI_USE_VERTEXAI",
                "GOOGLE_GENAI_USE_GCA"
            ]
        );
        assert!(Gemini.ancestor_exclusion(&["/x".into()]).is_none());
    }

    #[test]
    fn manifest_is_honest() {
        let m = Gemini.manifest();
        assert_eq!(m.id, "gemini");
        assert_eq!(m.binary_env, "RHAND_GEMINI_BIN");
        assert!(m.efforts.is_empty());
        assert!(m.billing_sensitive_env.iter().any(|k| k == "GEMINI_MODEL"));
        assert_eq!(m.capabilities.effort, Support::Unsupported);
        assert_eq!(m.capabilities.output_schema, Support::Unsupported);
        assert_eq!(m.capabilities.persona, Support::Unsupported);
        assert_eq!(m.capabilities.session_reader, Support::Supported);
    }

    #[test]
    fn allow_web_is_refused_before_spawn() {
        let mut r = req("hi");
        r.allow_web = true;
        assert!(
            matches!(Gemini.command(&r, &ctx()), Err(RhandError::Unsupported(m)) if m.contains("gemini") && m.contains("--allow-web"))
        );
    }
}
