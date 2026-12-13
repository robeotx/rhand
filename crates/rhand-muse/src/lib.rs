//! rhand harness adapter for Meta Muse Code (`muse exec --json`).
//!
//! Re-verified against Muse Code 1.4.14 (1.4.14-R7309.1) on linux: `muse exec --help`,
//! `muse exec --json --provider echo` (offline, real JSONL), and real failing runs on the
//! `meta` provider. A 1.4.14 `muse-spark-1.3` success capture now verifies basic text and
//! usage; quota failures and permission enforcement remain unverified. Layout: lib.rs (Harness impl + command),
//! parse.rs (live StreamParser). There is deliberately no SessionReader: Muse's on-disk
//! retained format is undocumented (1.4.14 uses framed JSONL).

pub mod parse;
mod resume;
pub mod sandbox;
mod tools;

use rhand_core::*;
use std::path::{Path, PathBuf};

/// `muse exec --reasoning-effort` values. `none` is listed in `--help` but refused by the
/// `meta` provider ("--reasoning-effort none is not supported with --provider meta",
/// captured live), so it is not offered.
pub const EFFORTS: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "max", "ultra"];

/// Prompt is delivered with `--prompt-file`: `muse exec` does not read the prompt from stdin
/// (`-` is taken as the literal prompt "-", verified with the echo provider).
pub const PROMPT_FILE: &str = "muse-prompt.txt";
/// File name of the output schema written into the run dir for `--output-schema`.
pub const SCHEMA_FILE: &str = "muse-output-schema.json";

pub struct Muse;

impl Muse {
    pub fn new() -> Self {
        Muse
    }
}

impl Default for Muse {
    fn default() -> Self {
        Muse
    }
}

/// `muse --session-id` refuses anything that is not a UUID (verified: "invalid --session-id").
fn is_uuid(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.len() == 5
        && [8, 4, 4, 4, 12]
            .iter()
            .zip(&parts)
            .all(|(n, p)| p.len() == *n && p.chars().all(|c| c.is_ascii_hexdigit()))
}

/// A variable as the muse child will see it: request env, then the route's `env_set`, then a
/// route `env_unset` removes it, else the process env. An empty value counts as unset.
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

/// The native provider's credential file (1.4.14): `$XDG_CONFIG_HOME/muse/auth.json`,
/// else `$HOME/.config/muse/auth.json`. `MUSE_AUTH_PATH` only affects the launcher's
/// download credentials, not the native provider; never attribute that file to a run.
pub fn resolve_auth_path(get: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if let Some(x) = get("XDG_CONFIG_HOME") {
        return Some(PathBuf::from(x).join("muse").join("auth.json"));
    }
    let home = PathBuf::from(get("HOME")?);
    Some(home.join(".config").join("muse").join("auth.json"))
}

/// [`resolve_auth_path`] over the child's effective env for this request.
pub fn muse_auth_path(req: Option<&RunRequest>) -> Option<PathBuf> {
    let path = resolve_auth_path(|k| child_env_var(req, k))?;
    if path.is_absolute() {
        return Some(path);
    }
    let cwd = std::env::current_dir().ok()?;
    let cwd = req
        .and_then(|r| r.cwd.as_ref())
        .map(|c| cwd.join(c))
        .unwrap_or(cwd);
    Some(cwd.join(path))
}

/// Is a NON-EMPTY `META_API_KEY` in the environment the child will see? Mirrors the
/// supervisor's overlay order: request env wins, then the route's env_set, then a route
/// unset removes it, else the ambient value. An empty value is treated as absent.
pub fn api_key_in_child_env(req: &RunRequest) -> bool {
    const K: &str = "META_API_KEY";
    let value = req
        .env
        .get(K)
        .cloned()
        .or_else(|| req.route.as_ref().and_then(|r| r.env_set.get(K).cloned()))
        .or_else(|| {
            let unset = req
                .route
                .as_ref()
                .is_some_and(|r| r.env_unset.iter().any(|k| k == K));
            if unset {
                None
            } else {
                std::env::var(K).ok()
            }
        });
    value.is_some_and(|v| !v.trim().is_empty())
}

/// Facts (never secrets) from the auth file's `providers.meta`: the credential mechanism
/// and whether a subscription is active. Only these non-secret fields are read out.
pub fn stored_login_facts(auth_file: &Path) -> Option<String> {
    let text = std::fs::read_to_string(auth_file).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let meta = v.pointer("/providers/meta")?;
    let field = |k: &str| {
        meta.get(k)
            .map(|x| x.to_string().trim_matches('"').to_string())
    };
    Some(format!(
        "muse auth.json providers.meta: mechanism={} obtained_via={} subs_active={} has_api_key_field={}",
        field("mechanism").unwrap_or_else(|| "?".into()),
        field("obtained_via").unwrap_or_else(|| "?".into()),
        field("subs_active").unwrap_or_else(|| "?".into()),
        meta.get("api_key").is_some(),
    ))
}

/// Billing evidence available BEFORE the run. Docs (/muse-code/auth): "Muse Code uses
/// `META_API_KEY` if set, then a stored key, and only then a stored browser session", and
/// (/muse-code/subscriptions) additional API keys are billed pay-as-you-go. So an ambient
/// `META_API_KEY` means this run is NOT on the subscription.
pub fn billing_evidence(req: &RunRequest, auth_file: Option<&Path>) -> Option<String> {
    let stored = auth_file.and_then(stored_login_facts);
    if api_key_in_child_env(req) {
        let mut s = "META_API_KEY is set in the child environment: Muse Code prefers it over any stored login, so this run bills pay-as-you-go API usage, NOT the subscription".to_string();
        if let Some(st) = stored {
            s.push_str(&format!(" (stored login present but overridden; {st})"));
        }
        Some(s)
    } else {
        stored.map(|st| format!("{st}; no META_API_KEY in child env (docs precedence: env key > stored key > browser sign-in)"))
    }
}

/// [`billing_evidence`] with the auth file resolved exactly as the child will (hosted mode
/// relocates it with `XDG_CONFIG_HOME` / `HOME`).
pub fn billing_evidence_for(req: &RunRequest) -> Option<String> {
    billing_evidence(req, muse_auth_path(Some(req)).as_deref())
}

/// `META_API_KEY` in the child env beats any stored login (docs precedence), so it
/// proves pay-as-you-go. A stored login alone does not prove the subscription.
/// Only the value-aware evidence counts: the child env key NAMES include empty values.
pub fn billing_of(evidence: &str, _child_env_keys: &[String]) -> Option<Billing> {
    evidence
        .starts_with("META_API_KEY is set")
        .then_some(Billing::Payg)
}

/// Reject a value the native CLI could read as a flag, or that smuggles a control
/// character into argv (ids and models may come from untrusted text).
pub fn argv_value<'a>(what: &str, v: &'a str) -> Result<&'a str, RhandError> {
    if v.starts_with('-') || v.contains(['\0', '\r', '\n']) {
        return Err(RhandError::Unsupported(format!(
            "muse {what} {v:?} is not a safe argument (it starts with '-' or contains NUL/CR/LF); pass a plain value"
        )));
    }
    Ok(v)
}

fn validate_resume(req: &RunRequest) -> Result<(), Failure> {
    if let Some(id) = &req.resume {
        if id.trim().is_empty() || argv_value("resume id", id).is_err() || !is_uuid(id) {
            let mut failure = Failure::new(
                FailureClass::InvalidRequest,
                format!("muse resume id {id:?} is invalid; pass a session UUID reported by rhand, without flag syntax or NUL/CR/LF, or omit --resume to start a fresh session"),
                "adapter",
            );
            failure.native_code = Some("invalid_resume_id".into());
            return Err(failure);
        }
    }
    Ok(())
}

impl Harness for Muse {
    fn sandbox_probe(
        &self,
        req: &RunRequest,
        ctx: &LaunchContext,
    ) -> Result<Option<SandboxProbe>, RhandError> {
        sandbox::probe(req, &ctx.binary)
    }
    fn preflight(&self, req: &RunRequest) -> Result<(), Failure> {
        validate_resume(req)?;
        resume::preflight(req)
    }

    fn billing_from_evidence(&self, evidence: &str, child_env_keys: &[String]) -> Option<Billing> {
        billing_of(evidence, child_env_keys)
    }

    /// Locators per ISO §1, §2.4 (muse 1.4.12). Ancestor behavior is unverified (ISO §5).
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
                    &[("XDG_CONFIG_HOME", "muse")],
                    ".config/muse",
                    1,
                ),
                loc(
                    LocatorKind::AuthFile,
                    &[
                        ("MUSE_AUTH_PATH", ""),
                        ("XDG_CONFIG_HOME", "muse/auth.json"),
                    ],
                    ".config/muse/auth.json",
                    0,
                ),
                loc(
                    LocatorKind::Data,
                    &[("XDG_DATA_HOME", "muse")],
                    ".local/share/muse",
                    2,
                ),
            ],
            auth_env: vec!["META_API_KEY".into()],
            preflight: false,
            login_args: Some(vec!["login".into()]),
            // `muse logout` is the only free probe found and it is weak (ISO §1): none declared.
            status_args: Vec::new(),
            ancestors: None,
        })
    }

    fn manifest(&self) -> HarnessManifest {
        use Support::*;
        HarnessManifest {
            id: "muse".into(),
            display_name: "Meta Muse Code".into(),
            default_binary: "muse".into(),
            binary_env: "RHAND_MUSE_BIN".into(),
            efforts: EFFORTS.iter().map(|s| s.to_string()).collect(),
            // Takes priority over the stored login/subscription and bills pay-as-you-go.
            // 1.4.14: provider key/headers and the launcher's credential-path override.
            billing_sensitive_env: vec![
                "META_API_KEY".into(),
                "MUSE_AUTH_PATH".into(),
                "MUSE_CUSTOM_HEADERS".into(),
            ],
            // Keep capability grades conservative: the one-turn Meta smoke does not
            // establish provider semantics, schema support, or permission enforcement.
            capabilities: Capabilities {
                streaming_events: Unverified,
                resume: Unverified,
                output_schema: Unverified,
                persona: Unsupported,
                effort: Unverified,
                perms_read_only: Unverified,
                perms_workspace_write: Unverified,
                perms_yolo: Unverified,
                usage: Unverified,
                served_model: Unverified,
                billing_evidence: Unverified,
                session_reader: Unsupported,
            },
            version_args: vec!["--version".into()],
        }
    }

    fn command(&self, req: &RunRequest, ctx: &LaunchContext) -> Result<CommandSpec, RhandError> {
        validate_resume(req).map_err(|failure| RhandError::Config(failure.message))?;
        let mut args: Vec<String> = vec!["exec".into(), "--json".into()];

        if req.allow_web {
            return Err(RhandError::Unsupported(
                "muse has no native switch to enable web tools (`muse exec --help` exposes only --disable-web-tools). Drop --allow-web to use Muse's default posture, or use -H claude / -H codex for --allow-web".into(),
            ));
        }
        if req.persona.is_some() {
            return Err(RhandError::Unsupported(
                "muse has no documented system-prompt/persona flag for `muse exec`; put the instructions at the top of the prompt, or use a harness with persona support (claude, codex)".into(),
            ));
        }
        if let Some(model) = &req.model {
            args.extend(["--model".into(), argv_value("model", model)?.to_string()]);
        }
        if let Some(effort) = &req.effort {
            if !EFFORTS.contains(&effort.as_str()) {
                return Err(RhandError::Unsupported(format!(
                    "muse effort '{effort}' is not one of: {} (`none` is rejected by the meta provider; use `minimal` for the lowest tier)",
                    EFFORTS.join(", ")
                )));
            }
            args.extend(["--reasoning-effort".into(), effort.clone()]);
        }
        match req.perms {
            Perms::Native => {}
            // Documented (changelog 1.4.3): these flags stop offering the write/shell tools
            // to the model. Muse's named `Read-only` permission profile exists, but its
            // `--permission-profile` id is not documented, so it is not used.
            Perms::ReadOnly => args.extend(["--disable-write".into(), "--disable-shell".into()]),
            // Docs (/muse-code/permissions): `--disable-approval` skips prompts, sandbox stays on.
            Perms::WorkspaceWrite => args.push("--disable-approval".into()),
            // Docs: `--yolo` disables approval AND sandbox and trusts the workspace.
            Perms::Yolo => args.push("--yolo".into()),
        }
        if req.disable_sandbox {
            args.push("--disable-sandbox".into());
        }
        let mut files = vec![(ctx.run_dir.join(PROMPT_FILE), req.prompt.clone())];
        if let Some(schema) = &req.output_schema {
            let path = ctx.run_dir.join(SCHEMA_FILE);
            files.push((path.clone(), serde_json::to_string_pretty(schema)?));
            args.extend([
                "--output-schema".into(),
                path.to_string_lossy().into_owned(),
            ]);
        }
        if let Some(id) = &req.resume {
            args.extend(["--session-id".into(), id.clone()]);
        }
        args.extend(req.extra_args.iter().cloned());
        args.extend([
            "--prompt-file".into(),
            ctx.run_dir.join(PROMPT_FILE).to_string_lossy().into_owned(),
        ]);

        let mut env_unset = session_env::unset();
        // 1.4.14 copies these ambient values into retained `spawned_by` metadata.
        env_unset.extend(
            [
                "MUSE_PARENT_SESSION_ID",
                "MUSE_PARENT_SESSION_PROJECT",
                "MUSE_PARENT_SESSION_THREAD",
            ]
            .map(str::to_owned),
        );
        Ok(CommandSpec {
            program: sandbox::resolve_binary(&ctx.binary)?,
            args,
            stdin: None,
            env_set: Default::default(),
            env_unset,
            cwd: req.cwd.clone(),
            files,
        })
    }

    fn parser(&self, req: &RunRequest) -> Box<dyn StreamParser> {
        let billing = billing_evidence_for(req);
        Box::new(parse::MuseParser::new(req.output_schema.is_some(), billing))
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn resume_ids_are_validated_before_launch() {
        let mut request = req();
        for id in ["", " ", "\t", "\u{2003}", "--latest", "bad\nid"] {
            request.resume = Some(id.into());
            let failure = Muse.preflight(&request).expect_err(id);
            assert_eq!(failure.class, FailureClass::InvalidRequest, "{id:?}");
            assert_eq!(failure.native_code.as_deref(), Some("invalid_resume_id"));
            assert!(Muse.command(&request, &ctx()).is_err(), "{id:?}");
        }
    }
    use super::*;

    fn ctx() -> LaunchContext {
        LaunchContext {
            binary: "/bin/muse".into(),
            run_dir: "/runs/r1".into(),
        }
    }

    fn req() -> RunRequest {
        RunRequest {
            prompt: "hi".into(),
            harness: "muse".into(),
            ..Default::default()
        }
    }

    #[test]
    fn flag_like_or_control_values_are_rejected() {
        for bad in ["-x", "--evil=1", "a\nb", "a\rb", "a\0b"] {
            let mut r = req();
            r.model = Some(bad.into());
            assert!(
                matches!(Muse.command(&r, &ctx()), Err(RhandError::Unsupported(m)) if m.contains("not a safe argument")),
                "model {bad:?}"
            );
            let mut r = req();
            r.resume = Some(bad.into());
            assert!(Muse.command(&r, &ctx()).is_err(), "resume {bad:?}");
        }
    }

    #[test]
    fn native_minimal_command_uses_prompt_file() {
        let spec = Muse.command(&req(), &ctx()).unwrap();
        assert_eq!(
            spec.args,
            [
                "exec",
                "--json",
                "--prompt-file",
                "/runs/r1/muse-prompt.txt"
            ]
        );
        assert_eq!(spec.stdin, None);
        assert_eq!(
            spec.files,
            vec![(PathBuf::from("/runs/r1/muse-prompt.txt"), "hi".to_string())]
        );
    }

    #[test]
    fn full_command() {
        let mut r = req();
        r.model = Some("muse-spark-1.2".into());
        r.effort = Some("low".into());
        r.perms = Perms::ReadOnly;
        r.output_schema = Some(serde_json::json!({"type":"object"}));
        r.resume = Some("11111111-2222-7333-8444-555555555555".into());
        r.extra_args = vec!["--max-model-steps".into(), "5".into()];
        r.cwd = Some("/work".into());
        let spec = Muse.command(&r, &ctx()).unwrap();
        assert_eq!(
            spec.args,
            [
                "exec",
                "--json",
                "--model",
                "muse-spark-1.2",
                "--reasoning-effort",
                "low",
                "--disable-write",
                "--disable-shell",
                "--output-schema",
                "/runs/r1/muse-output-schema.json",
                "--session-id",
                "11111111-2222-7333-8444-555555555555",
                "--max-model-steps",
                "5",
                "--prompt-file",
                "/runs/r1/muse-prompt.txt"
            ]
        );
        assert_eq!(spec.files.len(), 2);
        assert_eq!(spec.cwd, Some(PathBuf::from("/work")));
    }

    #[test]
    fn perms_map_to_documented_flags() {
        let flags = |p| {
            let mut r = req();
            r.perms = p;
            let args = Muse.command(&r, &ctx()).unwrap().args;
            args[2..args.len() - 2].to_vec()
        };
        assert_eq!(flags(Perms::Native), Vec::<String>::new());
        assert_eq!(flags(Perms::WorkspaceWrite), ["--disable-approval"]);
        assert_eq!(flags(Perms::Yolo), ["--yolo"]);
        assert_eq!(
            flags(Perms::ReadOnly),
            ["--disable-write", "--disable-shell"]
        );
    }

    #[test]
    fn unsupported_asks_fail_loud() {
        let mut r = req();
        r.persona = Some(Persona {
            name: "p".into(),
            system_prompt: "s".into(),
            source: None,
        });
        let e = Muse.command(&r, &ctx()).unwrap_err().to_string();
        assert!(e.contains("unsupported") && e.contains("prompt"), "{e}");
        let mut r = req();
        r.effort = Some("none".into());
        let e = Muse.command(&r, &ctx()).unwrap_err().to_string();
        assert!(e.contains("minimal"), "{e}");
        let mut r = req();
        r.resume = Some("not-a-uuid".into());
        assert!(matches!(
            Muse.command(&r, &ctx()),
            Err(RhandError::Config(_))
        ));
    }

    #[test]
    fn manifest_is_honest() {
        let m = Muse.manifest();
        assert_eq!(
            m.billing_sensitive_env,
            ["META_API_KEY", "MUSE_AUTH_PATH", "MUSE_CUSTOM_HEADERS"]
        );
        assert_eq!(m.binary_env, "RHAND_MUSE_BIN");
        assert_eq!(m.capabilities.session_reader, Support::Unsupported);
        assert!(Muse.sessions().is_none());
    }

    #[test]
    fn billing_evidence_names_payg_when_api_key_present() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join("auth.json"),
            r#"{"providers":{"meta":{"mechanism":"oauth","obtained_via":"device_code","subs_active":true,"access_token":"SECRET","api_key":"SECRET2","user_email":"a@b"}}}"#,
        )
        .unwrap();
        // Subscription path: stored login, no env key.
        let mut r = req();
        r.route = Some(Route {
            name: "x".into(),
            env_unset: vec!["META_API_KEY".into()],
            ..Default::default()
        });
        let e = billing_evidence(&r, Some(&d.path().join("auth.json"))).unwrap();
        assert!(
            e.contains("mechanism=oauth")
                && e.contains("subs_active=true")
                && !e.contains("SECRET")
                && !e.contains("a@b"),
            "{e}"
        );
        // PAYG path: env key present beats the stored login.
        let mut r = req();
        r.env.insert("META_API_KEY".into(), "k".into());
        let e = billing_evidence(&r, Some(&d.path().join("auth.json"))).unwrap();
        assert!(
            e.contains("pay-as-you-go") && e.contains("NOT the subscription"),
            "{e}"
        );
        assert!(api_key_in_child_env(&r));
        // An empty key is absent, and an empty request value overrides the route's key.
        let mut r = req();
        r.env.insert("META_API_KEY".into(), "  ".into());
        r.route = Some(Route {
            name: "x".into(),
            env_set: [("META_API_KEY".to_string(), "k".to_string())].into(),
            ..Default::default()
        });
        assert!(!api_key_in_child_env(&r));
        assert!(!billing_evidence(&r, Some(&d.path().join("auth.json")))
            .unwrap()
            .contains("pay-as-you-go"));
    }
}

#[cfg(test)]
mod auth_path_tests {
    use super::*;
    use std::collections::HashMap;

    const LOGIN: &str = r#"{"providers":{"meta":{"mechanism":"oauth","obtained_via":"device_code","subs_active":true}}}"#;

    fn write_auth(dir: &Path, marker: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let f = dir.join("auth.json");
        std::fs::write(&f, LOGIN.replace("device_code", marker)).unwrap();
        f
    }

    fn resolve(env: &[(&str, &Path)], default_home: &Path) -> Option<PathBuf> {
        let mut m: HashMap<&str, String> = env
            .iter()
            .map(|(k, v)| (*k, v.to_string_lossy().into_owned()))
            .collect();
        m.entry("HOME")
            .or_insert_with(|| default_home.to_string_lossy().into_owned());
        resolve_auth_path(|k| m.get(k).cloned())
    }

    fn unset_both() -> Route {
        Route {
            name: "x".into(),
            env_unset: vec!["MUSE_AUTH_PATH".into(), "XDG_CONFIG_HOME".into()],
            ..Default::default()
        }
    }

    /// The child-view layers behind `muse_auth_path`, each independent of the process env:
    /// an empty value is unset and does NOT fall through to a lower layer of the same name,
    /// request env beats route `env_set`, route `env_unset` blocks the ambient value.
    #[test]
    fn child_env_layers_apply_to_the_auth_path() {
        let t = tempfile::tempdir().unwrap();
        let p = |s: &str| t.path().join(s);
        let set = |r: &mut RunRequest, k: &str, v: &Path| {
            r.env.insert(k.into(), v.to_string_lossy().into());
        };

        // The launcher override never changes the native provider's auth path.
        let mut r = RunRequest::default();
        set(&mut r, "MUSE_AUTH_PATH", &p("ignored.json"));
        set(&mut r, "XDG_CONFIG_HOME", &p("xdg"));
        assert_eq!(muse_auth_path(Some(&r)).unwrap(), p("xdg/muse/auth.json"));

        // Route env_set supplies the config root when the request has no such key.
        let mut r = RunRequest {
            route: Some(Route {
                name: "x".into(),
                env_set: [(
                    "XDG_CONFIG_HOME".to_string(),
                    p("via/route").to_string_lossy().into(),
                )]
                .into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            muse_auth_path(Some(&r)).unwrap(),
            p("via/route/muse/auth.json")
        );

        // An (empty) request value overrides the route's env_set and does not fall through to it.
        r.env.insert("XDG_CONFIG_HOME".into(), String::new());
        set(&mut r, "HOME", &p("h"));
        assert_eq!(
            muse_auth_path(Some(&r)).unwrap(),
            p("h/.config/muse/auth.json")
        );

        // Route env_unset hides the ambient values; HOME then decides.
        let mut r = RunRequest {
            route: Some(unset_both()),
            ..Default::default()
        };
        set(&mut r, "HOME", &p("h"));
        assert_eq!(
            muse_auth_path(Some(&r)).unwrap(),
            p("h/.config/muse/auth.json")
        );
    }

    /// Without HOME or XDG_CONFIG_HOME there is no native credential path.
    #[test]
    fn no_home_means_no_credential_path() {
        assert_eq!(resolve_auth_path(|_| None), None);
        let mut r = RunRequest {
            route: Some(unset_both()),
            ..Default::default()
        };
        r.env.insert("HOME".into(), String::new());
        assert_eq!(muse_auth_path(Some(&r)), None);
        assert_eq!(billing_evidence_for_unset_key(&r), None);
    }

    fn billing_evidence_for_unset_key(r: &RunRequest) -> Option<String> {
        let mut r = r.clone();
        r.route
            .as_mut()
            .unwrap()
            .env_unset
            .push("META_API_KEY".into());
        billing_evidence_for(&r)
    }

    #[test]
    fn native_auth_path_uses_xdg_then_home_and_ignores_launcher_override() {
        let t = tempfile::tempdir().unwrap();
        let (xdg, home) = (t.path().join("xdg"), t.path().join("home"));
        let via_home = write_auth(&home.join(".config/muse"), "from_home");
        let via_xdg = write_auth(&xdg.join("muse"), "from_xdg");
        let explicit = t.path().join("elsewhere/creds.json");
        std::fs::create_dir_all(explicit.parent().unwrap()).unwrap();
        std::fs::write(&explicit, LOGIN.replace("device_code", "from_path")).unwrap();

        let facts = |p: Option<PathBuf>| stored_login_facts(&p.unwrap()).unwrap();
        assert!(facts(resolve(&[], &home)).contains("from_home"));
        assert_eq!(
            resolve(&[("XDG_CONFIG_HOME", &xdg)], &home).unwrap(),
            via_xdg
        );
        assert!(facts(resolve(&[("XDG_CONFIG_HOME", &xdg)], &home)).contains("from_xdg"));
        let all = [
            ("XDG_CONFIG_HOME", xdg.as_path()),
            ("MUSE_AUTH_PATH", explicit.as_path()),
        ];
        assert_eq!(resolve(&all, &home).unwrap(), via_xdg);
        assert!(facts(resolve(&all, &home)).contains("from_xdg"));
        // HOME in the child's view beats the passwd home.
        let other = t.path().join("other");
        write_auth(&other.join(".config/muse"), "from_child_home");
        assert!(facts(resolve(&[("HOME", &other)], &home)).contains("from_child_home"));
        assert_ne!(via_home, via_xdg);
    }

    #[test]
    fn missing_auth_file_gives_no_stored_login_evidence() {
        let t = tempfile::tempdir().unwrap();
        let mut r = RunRequest::default();
        r.env.insert(
            "XDG_CONFIG_HOME".into(),
            t.path().join("absent").to_string_lossy().into(),
        );
        r.route = Some(Route {
            name: "x".into(),
            env_unset: vec!["META_API_KEY".into()],
            ..Default::default()
        });
        assert_eq!(
            muse_auth_path(Some(&r)).unwrap(),
            t.path().join("absent/muse/auth.json")
        );
        assert_eq!(billing_evidence_for(&r), None);
    }

    #[test]
    fn billing_follows_the_request_env_auth_path() {
        let t = tempfile::tempdir().unwrap();
        write_auth(&t.path().join("custom/muse"), "from_req_env");
        let mut r = RunRequest::default();
        r.env.insert(
            "XDG_CONFIG_HOME".into(),
            t.path().join("custom").to_string_lossy().into(),
        );
        r.route = Some(Route {
            name: "x".into(),
            env_unset: vec!["META_API_KEY".into()],
            ..Default::default()
        });
        let e = billing_evidence_for(&r).expect("stored login found under XDG_CONFIG_HOME");
        assert!(
            e.contains("from_req_env") && e.contains("subs_active=true"),
            "{e}"
        );
    }

    #[test]
    fn home_facts_match_the_pinned_binary() {
        let h = Muse.home().expect("muse declares locators");
        let auth = h
            .locators
            .iter()
            .find(|l| l.kind == LocatorKind::AuthFile)
            .unwrap();
        let env: Vec<_> = auth
            .env
            .iter()
            .map(|e| (e.var.as_str(), e.under.as_str()))
            .collect();
        assert_eq!(
            env,
            [
                ("MUSE_AUTH_PATH", ""),
                ("XDG_CONFIG_HOME", "muse/auth.json")
            ]
        );
        assert_eq!(
            (auth.under_home.as_str(), auth.depth),
            (".config/muse/auth.json", 0)
        );
        let data = h
            .locators
            .iter()
            .find(|l| l.kind == LocatorKind::Data)
            .unwrap();
        assert_eq!(
            (
                data.env[0].var.as_str(),
                data.under_home.as_str(),
                data.depth
            ),
            ("XDG_DATA_HOME", ".local/share/muse", 2)
        );
        assert!(h
            .locators
            .iter()
            .any(|l| l.kind == LocatorKind::Config && l.under_home == ".config/muse"));
        assert!(!h.preflight && h.ancestors.is_none());
        assert_eq!(h.auth_env, ["META_API_KEY"]);
        assert_eq!(h.login_args, Some(vec!["login".into()]));
        assert!(h.status_args.is_empty(), "no reliable free status probe");
    }

    #[test]
    fn allow_web_is_refused_before_spawn() {
        let req = RunRequest {
            prompt: "hi".into(),
            harness: "muse".into(),
            allow_web: true,
            ..Default::default()
        };
        let ctx = LaunchContext {
            binary: std::path::PathBuf::from("/usr/bin/muse"),
            run_dir: std::path::PathBuf::from("/tmp/run"),
        };
        assert!(
            matches!(Muse.command(&req, &ctx), Err(RhandError::Unsupported(m)) if m.contains("muse") && m.contains("--disable-web-tools"))
        );
    }
}

#[cfg(test)]
mod billing_tests {
    use super::*;

    #[test]
    fn billing_from_native_evidence() {
        // A key NAME alone (possibly empty-valued) is not evidence.
        assert_eq!(
            billing_of("test billing evidence", &["META_API_KEY".to_string()]),
            None
        );
        assert_eq!(
            billing_of("META_API_KEY is set in the child environment: ...", &[]),
            Some(Billing::Payg)
        );
        // A stored login alone never proves the subscription.
        assert_eq!(
            billing_of(
                "mechanism=oauth subs_active=true; no META_API_KEY in child env",
                &[]
            ),
            None
        );
    }

    #[test]
    fn route_meta_api_key_types_as_payg_and_unset_clears_it() {
        let dir = tempfile::tempdir().unwrap();
        let auth_file = dir.path().join("auth.json");
        std::fs::write(
            &auth_file,
            r#"{"providers":{"meta":{"mechanism":"oauth","obtained_via":"browser","subs_active":true}}}"#,
        )
        .unwrap();

        let mut payg_req = RunRequest {
            prompt: "hi".into(),
            harness: "muse".into(),
            ..Default::default()
        };
        payg_req.route = Some(Route {
            name: "file-key-route".into(),
            billing: Billing::Payg,
            env_set: [("META_API_KEY".into(), "fake-api-key-value".into())].into(),
            ..Default::default()
        });
        let ev = billing_evidence(&payg_req, Some(&auth_file)).expect("META_API_KEY evidence");
        assert!(ev.starts_with("META_API_KEY is set"), "{ev}");
        assert!(!ev.contains("fake-api-key-value"), "{ev}");
        assert_eq!(
            Muse.billing_from_evidence(&ev, &["META_API_KEY".into()]),
            Some(Billing::Payg)
        );

        let mut sub_req = RunRequest {
            prompt: "hi".into(),
            harness: "muse".into(),
            ..Default::default()
        };
        sub_req.route = Some(Route {
            name: "muse-subscription".into(),
            billing: Billing::Subscription,
            env_unset: vec!["META_API_KEY".into()],
            ..Default::default()
        });
        assert!(!api_key_in_child_env(&sub_req));
        let sub_ev = billing_evidence(&sub_req, Some(&auth_file)).expect("stored login evidence");
        assert!(sub_ev.contains("no META_API_KEY in child env"), "{sub_ev}");
        assert_eq!(Muse.billing_from_evidence(&sub_ev, &[]), None);
    }
}
