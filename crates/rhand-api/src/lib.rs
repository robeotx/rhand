//! rhand `api` harness: standard metered API calls (Anthropic Messages, and any
//! OpenAI-compatible `/chat/completions` endpoint: OpenAI, DeepSeek, OpenRouter,
//! local servers) through the same supervisor/run-store/result contract as the CLI
//! harnesses.
//!
//! The "process" is rhand itself: `Harness::command` returns `@self __api` with a JSON
//! [`ApiRequest`] on stdin; [`child_main`] (wired as the hidden `rhand __api`
//! subcommand) performs ONE non-streaming HTTP call and prints:
//!   line 1: `{"rhand_api_meta":{wire,url,model,key_env,tools_offered}}` (key env NAME only)
//!   line 2: the raw provider response body (compact JSON), exit 0 on HTTP 2xx, or
//!           `{"rhand_api_error":{status,retry_after,body}}` / `{"rhand_api_error":{transport}}`, exit 1
//!   config errors (no key, bad stdin): `{"rhand_api_error":{"config":"..."}}`, exit 3.
//! [`parse::ApiParser`] turns those lines into events and an honest Outcome.

pub mod child;
pub mod parse;

use rhand_core::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use child::{child_main, run_child};

/// Placeholder binary the supervisor resolves to `std::env::current_exe()`.
pub const SELF_BINARY: &str = "@self";

/// The JSON document written to the `rhand __api` child's stdin.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ApiRequest {
    /// `anthropic` | `openai`. None = child decides (RHAND_API_WIRE, else model prefix).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wire: Option<String>,
    pub model: String,
    /// Persona system prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub body: serde_json::Map<String, Value>,
}

/// Wire protocol. `openai` covers every OpenAI-compatible chat-completions server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wire {
    Anthropic,
    OpenAi,
}

pub const ANTHROPIC_DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
pub const OPENAI_DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";

fn normalize_endpoint(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return trimmed.to_ascii_lowercase();
    };
    let (host, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    format!(
        "{}://{}{}",
        scheme.to_ascii_lowercase(),
        host.to_ascii_lowercase(),
        path
    )
}

/// True only for a non-empty URL that, after trimming whitespace and trailing slashes
/// and lowercasing scheme+host, is not one of the built-in metered wire defaults.
pub fn is_custom_endpoint(url: &str) -> bool {
    let norm = normalize_endpoint(url);
    if norm.is_empty() {
        return false;
    }
    let defaults = [
        normalize_endpoint(ANTHROPIC_DEFAULT_BASE_URL),
        normalize_endpoint(OPENAI_DEFAULT_BASE_URL),
    ];
    !defaults.iter().any(|d| d == &norm)
}

impl Wire {
    pub fn parse(s: &str) -> Result<Wire, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "anthropic" => Ok(Wire::Anthropic),
            "openai" => Ok(Wire::OpenAi),
            other => Err(format!(
                "unknown RHAND_API_WIRE '{other}' (expected: anthropic, openai)"
            )),
        }
    }
    /// Default when nothing is configured: `claude*` models speak Anthropic, all else OpenAI.
    pub fn for_model(model: &str) -> Wire {
        if model.starts_with("claude") {
            Wire::Anthropic
        } else {
            Wire::OpenAi
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Wire::Anthropic => "anthropic",
            Wire::OpenAi => "openai",
        }
    }
    pub fn default_base_url(self) -> &'static str {
        match self {
            Wire::Anthropic => ANTHROPIC_DEFAULT_BASE_URL,
            Wire::OpenAi => OPENAI_DEFAULT_BASE_URL,
        }
    }
    /// The wire's standard key variable, used when `RHAND_API_KEY` is unset.
    pub fn standard_key_env(self) -> &'static str {
        match self {
            Wire::Anthropic => "ANTHROPIC_API_KEY",
            Wire::OpenAi => "OPENAI_API_KEY",
        }
    }
}

/// A config value as the child will see it: request env, then route overlay, then ambient.
fn visible_env(req: &RunRequest, key: &str) -> Option<String> {
    req.env
        .get(key)
        .cloned()
        .or_else(|| req.route.as_ref().and_then(|r| r.env_set.get(key).cloned()))
        .or_else(|| std::env::var(key).ok())
        .filter(|v| !v.is_empty())
}

pub struct Api;

impl Api {
    pub fn new() -> Self {
        Api
    }
}

impl Default for Api {
    fn default() -> Self {
        Api
    }
}

/// Billing from the API child's key-env evidence plus the effective `RHAND_API_BASE_URL`.
/// Only a standard metered key (`ANTHROPIC_API_KEY` / `OPENAI_API_KEY`) to a default endpoint
/// (`RHAND_API_BASE_URL` absent, blank, or a wire default) proves pay-as-you-go.
/// `RHAND_API_KEY` or a custom base URL carries no payer proof, so a route's
/// declaration stands (or billing remains unknown without a route).
pub fn billing_of(evidence: &str, base_url: Option<&str>) -> Option<Billing> {
    if base_url.is_some_and(is_custom_endpoint) {
        return None;
    }
    evidence
        .starts_with("metered api key from ")
        .then_some(Billing::Payg)
}

fn server_tools_model(model: &str) -> bool {
    model.trim_start().starts_with('@')
        || model.contains("@preset/")
        || model
            .split(':')
            .skip(1)
            .any(|suffix| suffix.trim().eq_ignore_ascii_case("online"))
}

pub fn validate_body(body: &serde_json::Map<String, Value>) -> Result<(), String> {
    for key in body.keys() {
        let normalized = key.to_ascii_lowercase().replace(['_', '-'], "");
        if matches!(
            normalized.as_str(),
            "model"
                | "messages"
                | "system"
                | "input"
                | "prompt"
                | "include"
                | "instructions"
                | "maxtokens"
                | "maxcompletiontokens"
                | "maxoutputtokens"
                | "responseformat"
                | "outputconfig"
                | "text"
                | "stream"
                | "streamoptions"
                | "effort"
                | "reasoning"
                | "reasoningeffort"
                | "reasoningsplit"
                | "enablethinking"
                | "thinking"
                | "thinkinglevel"
                | "thinkingconfig"
                | "tools"
                | "toolchoice"
                | "toolconfig"
                | "toolresources"
                | "maxtoolcalls"
                | "container"
                | "paralleltoolcalls"
                | "functions"
                | "functioncall"
                | "plugins"
                | "websearch"
                | "websearchoptions"
                | "servertools"
                | "mcptools"
                | "mcpservers"
                | "background"
                | "preset"
                | "models"
                | "extrabody"
                | "extra"
                | "builtintools"
                | "connectors"
                | "store"
                | "conversation"
                | "previousresponseid"
        ) || server_tools_model(key)
        {
            return Err(format!(
                "--body key '{key}' is reserved or requests provider-side tools"
            ));
        }
    }
    Ok(())
}

impl Harness for Api {
    fn isolates_mcp(&self) -> bool {
        true
    }

    fn preflight(&self, req: &RunRequest) -> Result<(), Failure> {
        if req.model.as_deref().is_some_and(server_tools_model) {
            let mut failure = Failure::new(
                FailureClass::InvalidRequest,
                "Use the plain model id. The api harness never asks a provider for server-side tools and refuses :online variants and model ids starting with @ or containing @preset/.",
                "preflight",
            );
            failure.native_code = Some("api_server_tools".into());
            return Err(failure);
        }
        Ok(())
    }

    fn billing_from_evidence(&self, evidence: &str, child_env_keys: &[String]) -> Option<Billing> {
        // Supervisor only includes RHAND_API_BASE_URL in child_env_keys when its value
        // passes `is_custom_endpoint`, so presence here denotes a custom endpoint.
        let custom = child_env_keys.iter().any(|k| k == "RHAND_API_BASE_URL");
        billing_of(evidence, custom.then_some("https://custom.invalid"))
    }

    fn secret_sources(&self, _req: &RunRequest) -> SecretSources {
        SecretSources {
            env: vec![
                "RHAND_API_KEY".into(),
                "OPENAI_API_KEY".into(),
                "ANTHROPIC_API_KEY".into(),
                "RHAND_API_BASE_URL".into(),
            ],
            ..SecretSources::default()
        }
    }

    fn manifest(&self) -> HarnessManifest {
        use Support::*;
        HarnessManifest {
            id: "api".into(),
            display_name: "API (Anthropic Messages / OpenAI-compatible)".into(),
            default_binary: SELF_BINARY.into(),
            binary_env: "RHAND_API_BIN".into(),
            // OpenAI-wire reasoning_effort is passed through verbatim (server validates).
            efforts: Vec::new(),
            // The API key IS the route; nothing ambient silently changes billing.
            billing_sensitive_env: Vec::new(),
            capabilities: Capabilities {
                // v0 is one non-streaming call: complete events, no deltas.
                streaming_events: Unsupported,
                resume: Unsupported,
                // Shapes doc-verified + mock-tested; openai json_schema live behavior varies by server.
                output_schema: Unverified,
                persona: Supported,
                effort: Unverified,
                perms_read_only: Supported,
                perms_workspace_write: Unsupported,
                perms_yolo: Unsupported,
                usage: Supported,
                served_model: Supported,
                billing_evidence: Supported,
                session_reader: Unsupported,
            },
            version_args: vec!["__api".into(), "--version".into()],
        }
    }

    fn command(&self, req: &RunRequest, ctx: &LaunchContext) -> Result<CommandSpec, RhandError> {
        if req.allow_web {
            return Err(RhandError::Unsupported(
                "the api harness executes no tools and has no native --allow-web switch; drop --allow-web, or use a CLI harness (-H claude / -H codex) for --allow-web".into(),
            ));
        }
        if req.resume.is_some() {
            return Err(RhandError::Unsupported(
                "the api harness is stateless (one request, no native session to resume); resume with a CLI harness (-H claude / -H codex) or include the prior context in the prompt".into(),
            ));
        }
        match req.perms {
            Perms::Native | Perms::ReadOnly => {}
            other => {
                return Err(RhandError::Unsupported(format!(
                    "--perms {other:?}: the api harness executes no tools; use a CLI harness (-H claude / -H codex) for workspace-write or yolo"
                )))
            }
        }
        if !req.extra_args.is_empty() {
            return Err(RhandError::Unsupported(
                "extra native args: the api harness has no native CLI to pass them to; configure it with RHAND_API_* env (route) instead".into(),
            ));
        }
        let model = req.model.clone().ok_or_else(|| {
            RhandError::Config("the api harness needs a model: pass -m <model>, or set model = \"<native-id>\" on the selected route in your rhand config".into())
        })?;
        let wire = match visible_env(req, "RHAND_API_WIRE") {
            Some(w) => Wire::parse(&w).map_err(RhandError::Config)?,
            None => Wire::for_model(&model),
        };
        let max_tokens = match visible_env(req, "RHAND_API_MAX_TOKENS") {
            Some(v) => Some(v.parse::<u64>().map_err(|_| {
                RhandError::Config(format!(
                    "RHAND_API_MAX_TOKENS '{v}' is not a positive integer"
                ))
            })?),
            None => None,
        };
        let body = req
            .env
            .get("RHAND_API_BODY")
            .map(|raw| serde_json::from_str::<serde_json::Map<String, Value>>(raw))
            .transpose()
            .map_err(|_| RhandError::Config("--body must be a JSON object".into()))?
            .unwrap_or_default();
        validate_body(&body).map_err(RhandError::Config)?;
        let body = ApiRequest {
            wire: Some(wire.name().into()),
            model,
            system: req.persona.as_ref().map(|p| p.system_prompt.clone()),
            prompt: req.prompt.clone(),
            output_schema: req.output_schema.clone(),
            effort: req.effort.clone(),
            max_tokens,
            body,
        };
        Ok(CommandSpec {
            program: ctx.binary.clone(),
            args: vec!["__api".into()],
            stdin: Some(serde_json::to_string(&body)?),
            env_set: Default::default(),
            env_unset: session_env::unset(),
            cwd: req.cwd.clone(),
            files: Vec::new(),
        })
    }

    fn parser(&self, req: &RunRequest) -> Box<dyn StreamParser> {
        Box::new(parse::ApiParser::new(req.output_schema.is_some()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> LaunchContext {
        LaunchContext {
            binary: "/usr/bin/rhand".into(),
            run_dir: "/runs/r1".into(),
        }
    }

    fn req(model: &str) -> RunRequest {
        RunRequest {
            prompt: "hi".into(),
            harness: "api".into(),
            model: Some(model.into()),
            ..Default::default()
        }
    }

    fn stdin_of(spec: &CommandSpec) -> ApiRequest {
        serde_json::from_str(spec.stdin.as_deref().unwrap()).unwrap()
    }

    #[test]
    fn command_carries_request_on_stdin() {
        let mut r = req("claude-haiku-4-5");
        r.persona = Some(Persona {
            name: "p".into(),
            system_prompt: "be terse".into(),
            source: None,
        });
        r.output_schema = Some(serde_json::json!({"type":"object"}));
        let spec = Api.command(&r, &ctx()).unwrap();
        assert_eq!(spec.program, std::path::PathBuf::from("/usr/bin/rhand"));
        assert_eq!(spec.args, ["__api"]);
        let body = stdin_of(&spec);
        assert_eq!(body.wire.as_deref(), Some("anthropic"));
        assert_eq!(body.system.as_deref(), Some("be terse"));
        assert_eq!(body.prompt, "hi");
        assert!(body.output_schema.is_some());
    }

    #[test]
    fn route_env_selects_wire_and_effort_passes_on_openai() {
        let mut r = req("deepseek-chat");
        r.effort = Some("low".into());
        r.route = Some(Route {
            name: "deepseek".into(),
            env_set: [("RHAND_API_WIRE".to_string(), "openai".to_string())].into(),
            ..Default::default()
        });
        let body = stdin_of(&Api.command(&r, &ctx()).unwrap());
        assert_eq!(body.wire.as_deref(), Some("openai"));
        assert_eq!(body.effort.as_deref(), Some("low"));
    }

    #[test]
    fn anthropic_wire_passes_effort_through() {
        let mut r = req("claude-haiku-4-5");
        r.effort = Some("medium".into());
        let body = stdin_of(&Api.command(&r, &ctx()).unwrap());
        assert_eq!(body.wire.as_deref(), Some("anthropic"));
        assert_eq!(body.effort.as_deref(), Some("medium"));
    }

    #[test]
    fn unsupported_asks_fail_loud() {
        for perms in [Perms::WorkspaceWrite, Perms::Yolo] {
            let mut r = req("gpt-5");
            r.perms = perms;
            assert!(
                matches!(Api.command(&r, &ctx()), Err(RhandError::Unsupported(m)) if m.contains("executes no tools"))
            );
        }
        let mut r = req("gpt-5");
        r.resume = Some("x".into());
        assert!(matches!(
            Api.command(&r, &ctx()),
            Err(RhandError::Unsupported(_))
        ));
        let mut r = req("gpt-5");
        r.perms = Perms::ReadOnly;
        assert!(Api.command(&r, &ctx()).is_ok());
        let mut r = req("gpt-5");
        r.allow_web = true;
        assert!(
            matches!(Api.command(&r, &ctx()), Err(RhandError::Unsupported(m)) if m.contains("api") && m.contains("--allow-web"))
        );
        let mut r = req("gpt-5");
        r.model = None;
        assert!(matches!(
            Api.command(&r, &ctx()),
            Err(RhandError::Config(_))
        ));
    }
}

#[cfg(test)]
mod billing_tests {
    use super::*;

    #[test]
    fn is_custom_endpoint_rejects_blank_and_wire_defaults_and_accepts_custom() {
        for not_custom in [
            "",
            "   ",
            "/",
            "///",
            ANTHROPIC_DEFAULT_BASE_URL,
            "https://api.anthropic.com/",
            "  HTTPS://API.ANTHROPIC.COM///  ",
            OPENAI_DEFAULT_BASE_URL,
            "https://api.openai.com/v1/",
            "HTTPS://Api.OpenAI.Com/v1//",
        ] {
            assert!(
                !is_custom_endpoint(not_custom),
                "expected not custom: {not_custom:?}"
            );
        }
        for custom in [
            "https://api.minimax.io/anthropic",
            "https://api.deepseek.com",
            "http://127.0.0.1:18080",
            "https://api.anthropic.com/proxy",
            "https://api.openai.com/v2",
        ] {
            assert!(is_custom_endpoint(custom), "expected custom: {custom:?}");
        }
    }

    #[test]
    fn billing_from_native_evidence() {
        // 1. Standard metered key without RHAND_API_BASE_URL, or with blank/default base URL -> Payg
        for base in [
            None,
            Some(""),
            Some("   "),
            Some(ANTHROPIC_DEFAULT_BASE_URL),
            Some("HTTPS://API.ANTHROPIC.COM/"),
            Some(OPENAI_DEFAULT_BASE_URL),
            Some("https://api.openai.com/v1/"),
        ] {
            assert_eq!(
                billing_of("metered api key from ANTHROPIC_API_KEY", base),
                Some(Billing::Payg),
                "anthropic base={base:?}"
            );
            assert_eq!(
                billing_of("metered api key from OPENAI_API_KEY", base),
                Some(Billing::Payg),
                "openai base={base:?}"
            );
        }
        // 2. Redirected standard key (custom RHAND_API_BASE_URL) -> None (unknown payer)
        assert_eq!(
            billing_of(
                "metered api key from ANTHROPIC_API_KEY",
                Some("https://api.minimax.io/anthropic")
            ),
            None
        );
        assert_eq!(
            billing_of(
                "metered api key from OPENAI_API_KEY",
                Some("https://api.deepseek.com")
            ),
            None
        );
        // 3. RHAND_API_KEY carries no payer proof (declared route stands; no-route is unknown)
        assert_eq!(billing_of("api key from RHAND_API_KEY", None), None);
        assert_eq!(
            billing_of(
                "api key from RHAND_API_KEY",
                Some("https://api.minimax.io/anthropic")
            ),
            None
        );
        assert_eq!(billing_of("", None), None);
    }
}
