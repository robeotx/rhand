//! Secret redaction for failure records. Applied to `failure.message`, warnings,
//! `ExitInfo.stderr_tail`, `route.billing_note`/`evidence` and Error events
//! before they are persisted or printed. Known header/credential values are also
//! removed from answer text and structured output; protocol constants stay intact.
//!
//! The threat list (URL userinfo, Bearer, `sk-` keys, `api_key=` params, bounded message)
//! is informed by t3code `ProviderFailure.ts` `redactProviderFailureText` (MIT);
//! independent implementation, no code copied.

/// Upper bound on a persisted `failure.message` (chars).
pub const FAILURE_MESSAGE_MAX: usize = 4000;
const MASK: &str = "<redacted>";

fn is_tok(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '*' | '~' | '+' | '/' | '=')
}

fn is_param_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.ends_with("key")
        || matches!(
            n.as_str(),
            "token" | "access_token" | "secret" | "password" | "client_secret"
        )
}

/// Mask bearer tokens, `sk-`/`sk-ant-` style keys (including masked echoes such
/// as `sk-****abcd`), `*key=`/`token=` parameter values and URL userinfo.
pub fn redact_secrets(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let at_boundary = |i: usize| {
        i == 0
            || !(chars[i - 1].is_ascii_alphanumeric() || chars[i - 1] == '_' || chars[i - 1] == '-')
    };
    let starts = |i: usize, pat: &str, ci: bool| {
        let p: Vec<char> = pat.chars().collect();
        i + p.len() <= chars.len()
            && chars[i..i + p.len()].iter().zip(&p).all(|(a, b)| {
                if ci {
                    a.eq_ignore_ascii_case(b)
                } else {
                    a == b
                }
            })
    };
    let tok_end = |mut j: usize| {
        while j < chars.len() && is_tok(chars[j]) {
            j += 1;
        }
        j
    };
    while i < chars.len() {
        // Bearer <token>
        if at_boundary(i) && starts(i, "bearer ", true) {
            let s = i + 7;
            let e = tok_end(s);
            if e > s {
                out.extend(&chars[i..s]);
                out.push_str(MASK);
                i = e;
                continue;
            }
        }
        // sk-..., sk-ant-..., sk-****abcd
        if at_boundary(i) && starts(i, "sk-", false) {
            let e = tok_end(i + 3);
            if e - (i + 3) >= 4 {
                out.push_str("sk-");
                out.push_str(MASK);
                i = e;
                continue;
            }
        }
        // name=value where name ends in "key" (api_key=, key=, x-api-key=) or is a token name.
        if chars[i] == '=' && i > 0 {
            let mut s = i;
            while s > 0
                && (chars[s - 1].is_ascii_alphanumeric() || matches!(chars[s - 1], '_' | '-'))
            {
                s -= 1;
            }
            let name: String = chars[s..i].iter().collect();
            if !name.is_empty() && is_param_name(&name) {
                let mut e = i + 1;
                while e < chars.len()
                    && !chars[e].is_whitespace()
                    && !matches!(chars[e], '&' | '"' | '\'' | '<' | '>' | ',' | ')')
                {
                    e += 1;
                }
                if e > i + 1 {
                    out.push('=');
                    out.push_str(MASK);
                    i = e;
                    continue;
                }
            }
        }
        // scheme://user:pass@host -> scheme://<redacted>@host
        if starts(i, "://", false) {
            let s = i + 3;
            let mut e = s;
            while e < chars.len()
                && !chars[e].is_whitespace()
                && !matches!(chars[e], '/' | '?' | '#' | '"' | '\'')
            {
                e += 1;
            }
            if let Some(at) = chars[s..e].iter().rposition(|c| *c == '@') {
                out.push_str("://");
                out.push_str(MASK);
                i = s + at; // continue at '@'
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// `redact_secrets`, then bound to `FAILURE_MESSAGE_MAX` chars.
pub fn redact_failure_message(input: &str) -> String {
    let r = redact_secrets(input);
    if r.chars().count() <= FAILURE_MESSAGE_MAX {
        return r;
    }
    let mut cut: String = r.chars().take(FAILURE_MESSAGE_MAX).collect();
    cut.push_str(" ... [truncated by rhand]");
    cut
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_every_secret_shape() {
        let cases = [
            (
                "Authorization: Bearer abc.DEF-123_x",
                "Authorization: Bearer <redacted>",
            ),
            (
                "key sk-ant-api03-AbCdEf123 rejected",
                "key sk-<redacted> rejected",
            ),
            (
                "Incorrect API key provided: sk-****abcd.",
                "Incorrect API key provided: sk-<redacted>",
            ),
            (
                "GET /v1?api_key=SECRET&x=1",
                "GET /v1?api_key=<redacted>&x=1",
            ),
            (
                "https://g.com/m?key=AIzaXYZ ok",
                "https://g.com/m?key=<redacted> ok",
            ),
            (
                "proxy https://bob:hunter2@proxy.local:8080/x",
                "proxy https://<redacted>@proxy.local:8080/x",
            ),
        ];
        for (i, o) in cases {
            assert_eq!(redact_secrets(i), o, "{i}");
        }
    }

    #[test]
    fn leaves_ordinary_text_and_env_names_alone() {
        for s in [
            "apiKeySource: ANTHROPIC_API_KEY",
            "task-sk-done",
            "risk-free",
            "https://example.com/a@b",
            "monkey=banana",
        ] {
            let r = redact_secrets(s);
            if s == "monkey=banana" {
                assert_eq!(r, "monkey=<redacted>"); // conservative: any *key= param
            } else {
                assert_eq!(r, s);
            }
        }
    }

    #[test]
    fn short_credential_keeps_typed_protocol_fields_and_mask_intact() {
        let req = rhand_core::RunRequest {
            prompt: "a".into(),
            extra_args: vec!["--header".into(), "X-Credential: a".into()],
            ..Default::default()
        };
        let scrub = Scrubber::from_request(&req);
        let safe = scrub.request(&req);
        assert_eq!(safe.prompt, MASK);
        assert_eq!(safe.perms, req.perms);
        assert_eq!(safe.extra_args[1], "X-Credential: <redacted>");
        assert_eq!(
            scrub.bytes(b"X-Credential: a").as_ref(),
            b"X-Credential: <redacted>"
        );
        assert_eq!(scrub.credential_str(MASK), MASK);
        assert_eq!(scrub.bytes(MASK.as_bytes()).as_ref(), MASK.as_bytes());
        let event = rhand_core::EventKind::Error {
            failure: rhand_core::Failure::new(
                rhand_core::FailureClass::InvalidRequest,
                "a",
                "adapter",
            ),
        };
        let safe: rhand_core::EventKind = scrub
            .typed(&event, &["/type", "/status", "/failure/class"], true)
            .unwrap();
        let rhand_core::EventKind::Error { failure } = safe else {
            panic!("event type changed")
        };
        assert_eq!(failure.class, rhand_core::FailureClass::InvalidRequest);
        assert_eq!(failure.message, MASK);
        let payload = serde_json::json!({"type":"tool_call", "input":{"a":"a"}});
        let safe: serde_json::Value = scrub.typed(&payload, &["/type"], true).unwrap();
        assert_eq!(safe["type"], "tool_call");
        assert_eq!(safe["input"]["a"], MASK);
        let config: rhand_config::Config = serde_json::from_value(serde_json::json!({
            "presets":{"p":{"perms":"native","extra_args":["--header","X-Credential: a"]}}
        }))
        .unwrap();
        let presets = redacted_presets(&config).unwrap();
        assert_eq!(presets["p"].extra_args[1], "X-Credential: <redacted>");
        assert_eq!(presets["p"].perms, config.presets["p"].perms);
        assert_eq!(config.presets["p"].extra_args[1], "X-Credential: a");
    }

    #[test]
    fn arbitrary_redacted_wrapper_cannot_hide_a_credential() {
        let mut scrub = Scrubber::default();
        scrub.credential("DistinctHeaderCanary123");
        let input = "<redacted:DistinctHeaderCanary123>";
        assert!(!scrub
            .credential_str(input)
            .contains("DistinctHeaderCanary123"));
        assert!(!String::from_utf8_lossy(&scrub.bytes(input.as_bytes()))
            .contains("DistinctHeaderCanary123"));
    }

    #[test]
    fn credential_delta_waits_for_a_longer_shared_prefix() {
        let mut scrub = Scrubber::default();
        scrub.credential("secret");
        scrub.credential("secret-suffix");
        for split in 6..13 {
            let mut pending = String::new();
            let (first, second) = "secret-suffix".split_at(split);
            assert_eq!(scrub.credential_delta(&mut pending, first, false), "");
            assert_eq!(scrub.credential_delta(&mut pending, second, false), MASK);
            assert!(pending.is_empty());
        }
        let mut pending = String::new();
        assert_eq!(scrub.credential_delta(&mut pending, "secret", false), "");
        assert_eq!(
            scrub.credential_delta(&mut pending, " ok", false),
            "<redacted> ok"
        );
        assert_eq!(
            scrub.credential_delta(&mut pending, "secret-su", true),
            MASK
        );
    }

    #[test]
    fn split_native_and_normalized_text_do_not_expose_credential_fragments() {
        let mut scrub = Scrubber::default();
        scrub.credential("DistinctHeaderCanary123");
        let mut pending = String::new();
        assert_eq!(
            scrub.credential_delta(&mut pending, "safe DistinctHeader", false),
            "safe "
        );
        assert_eq!(
            scrub.credential_delta(&mut pending, "Canary123 tail", false),
            "<redacted> tail"
        );
        assert!(pending.is_empty());
        assert_eq!(
            scrub.credential_delta(&mut pending, "DistinctHeader", false),
            ""
        );
        assert_eq!(scrub.credential_delta(&mut pending, "", true), MASK);
        assert!(pending.is_empty());
        let mut native_pending = std::collections::BTreeMap::new();
        let escaped = br#"{"message":"\u0044istinctHeaderCanary123"}"#;
        let safe: serde_json::Value =
            serde_json::from_slice(&scrub.native_line(escaped, &mut native_pending)).unwrap();
        assert_eq!(safe["message"], MASK);
        for text in ["safe DistinctHeader", "Canary123 tail"] {
            let line =
                serde_json::json!({"type":"response.output_text.delta", "delta":text}).to_string();
            let safe: serde_json::Value =
                serde_json::from_slice(&scrub.native_line(line.as_bytes(), &mut native_pending))
                    .unwrap();
            assert!(!safe["delta"].as_str().unwrap().contains(text), "{safe}");
            assert_eq!(safe["type"], "response.output_text.delta");
        }
    }

    #[test]
    fn bounds_message_length() {
        let m = redact_failure_message(&"x".repeat(10_000));
        assert!(
            m.chars().count() < FAILURE_MESSAGE_MAX + 40 && m.ends_with("[truncated by rhand]")
        );
    }
}

/// Exact-value scrubber: every secret VALUE rhand injected into the child
/// (route `env_set`, request `env`; values of 8+ bytes) is replaced by
/// `<redacted:ENV_NAME>` in what the supervisor persists or prints: raw logs,
/// events (except AssistantText/TextDelta content), failure, warnings,
/// stderr_tail, billing note/evidence. Never `final_text`/`structured_output`.
/// Confirmed header/credential inputs additionally use `credentials`, with no length
/// threshold or answer exemption. Native capture retains an overlap across pieces.
#[derive(Debug, Clone, Default)]
pub struct Scrubber {
    /// (value, placeholder), longest value first so overlapping secrets mask fully.
    pairs: Vec<(String, String)>,
    /// Confirmed header/credential values: scrub even short values and answer text.
    credentials: Vec<(String, String)>,
    header_names: std::collections::BTreeSet<String>,
}

/// Shortest injected value that is scrubbed (shorter ones would mangle text).
pub const SCRUB_MIN_LEN: usize = 8;

fn header_name_len(bytes: &[u8], names: &std::collections::BTreeSet<String>) -> Option<usize> {
    names.iter().find_map(|name| {
        if name.is_empty() {
            return None;
        }
        let tail = bytes.strip_prefix(name.as_bytes())?;
        let next = tail
            .iter()
            .copied()
            .find(|c| !matches!(c, b' ' | b'\\' | b'"' | b'\''));
        matches!(next, Some(b':' | b'=')).then_some(name.len())
    })
}

fn replace_pairs(
    input: &str,
    pairs: &[(String, String)],
    names: &std::collections::BTreeSet<String>,
) -> String {
    let mut output = String::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        let rest = &input[i..];
        if let Some(len) = header_name_len(rest.as_bytes(), names) {
            output.push_str(&rest[..len]);
            i += len;
            continue;
        }
        if let Some(mask) = std::iter::once(MASK)
            .chain(pairs.iter().map(|(_, p)| p.as_str()))
            .find(|mask| rest.starts_with(mask))
        {
            output.push_str(mask);
            i += mask.len();
            continue;
        }
        if let Some((value, mask)) = pairs.iter().find(|(v, _)| rest.starts_with(v)) {
            output.push_str(mask);
            i += value.len();
        } else {
            let c = rest.chars().next().expect("nonempty suffix");
            output.push(c);
            i += c.len_utf8();
        }
    }
    output
}

fn header_env(name: &str) -> bool {
    name.to_ascii_uppercase().ends_with("_HEADERS") || name.eq_ignore_ascii_case("HEADERS")
}

fn credential_env(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    [
        "API_KEY",
        "AUTH_TOKEN",
        "ACCESS_TOKEN",
        "PASSWORD",
        "CLIENT_SECRET",
        "SECRET",
    ]
    .iter()
    .any(|suffix| name == *suffix || name.ends_with(&format!("_{suffix}")))
}

impl Scrubber {
    pub(crate) fn extend(&mut self, other: Self) {
        self.pairs.extend(other.pairs);
        self.credentials.extend(other.credentials);
        self.header_names.extend(other.header_names);
        self.pairs.sort_by_key(|p| std::cmp::Reverse(p.0.len()));
        self.credentials
            .sort_by_key(|p| std::cmp::Reverse(p.0.len()));
    }

    pub fn from_request(req: &rhand_core::RunRequest) -> Scrubber {
        Self::from_request_inputs(req, true)
    }

    /// Scrub an authority refusal using request values without opening native config paths.
    pub fn from_request_metadata(req: &rhand_core::RunRequest) -> Scrubber {
        Self::from_request_inputs(req, false)
    }

    fn from_request_inputs(req: &rhand_core::RunRequest, inspect_config: bool) -> Scrubber {
        let route = req.route.iter().flat_map(|r| r.env_set.iter());
        let mut scrub = Scrubber {
            pairs: Vec::new(),
            credentials: Vec::new(),
            header_names: Default::default(),
        };
        for (k, v) in route.chain(req.env.iter()) {
            scrub.injected_env(k, v);
        }
        scrub.headers_in_args(&req.extra_args);
        if inspect_config {
            let mut env = std::env::vars().collect::<std::collections::BTreeMap<_, _>>();
            if let Some(route) = &req.route {
                for key in &route.env_unset {
                    env.remove(key);
                }
                env.extend(route.env_set.clone());
            }
            env.extend(req.env.clone());
            scrub.config_args(&req.extra_args, &["-c".into(), "--config".into()], &env);
        }
        for (k, v) in req
            .route
            .iter()
            .flat_map(|r| r.env_set.iter())
            .chain(req.env.iter())
        {
            scrub.env_header(k, v);
            if credential_env(k) {
                scrub.credential(v);
            }
            scrub.url_credentials(v);
        }
        scrub
    }
    pub fn for_config_request(
        req: &rhand_core::RunRequest,
        harness: &dyn rhand_core::Harness,
        config: &rhand_config::Config,
    ) -> Result<Self, rhand_core::RhandError> {
        let mut scrub = Self::for_launch(req, harness)?;
        // Config retains the declared table even when command validation returns early.
        if let Some(table) = config.harnesses.get(&req.harness) {
            scrub.declared_inputs(table, req);
        }
        Ok(scrub)
    }

    fn declared_inputs(&mut self, value: &serde_json::Value, req: &rhand_core::RunRequest) {
        if let Some(table) = value.as_object() {
            if let Some(env) = table.get("env").and_then(serde_json::Value::as_object) {
                for (name, value) in env {
                    if let Some(value) = value.as_str() {
                        self.env_header(name, value);
                        if credential_env(name) {
                            self.credential(value);
                        }
                    }
                }
            }
            for value in table.values() {
                self.declared_inputs(value, req);
            }
        } else if let Some(args) = value.as_array() {
            let args: Vec<String> = args
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(|arg| {
                    arg.replace("{model}", req.model.as_deref().unwrap_or("{model}"))
                        .replace("{effort}", req.effort.as_deref().unwrap_or("{effort}"))
                })
                .collect();
            self.headers_in_args(&args);
        }
    }

    pub fn for_launch(
        req: &rhand_core::RunRequest,
        harness: &dyn rhand_core::Harness,
    ) -> Result<Self, rhand_core::RhandError> {
        let ctx = rhand_core::LaunchContext {
            binary: std::path::PathBuf::from(harness.manifest().default_binary),
            run_dir: std::path::PathBuf::from("<run_dir>"),
        };
        let preview = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if req.mailbox {
                harness.held_command(req, &ctx)
            } else {
                harness.command(req, &ctx)
            }
        }))
        .ok()
        .and_then(Result::ok);
        Self::for_harness(req, harness, preview.as_ref())
    }

    /// Collect credential values before request persistence. A command preview exposes declared
    /// harness argv/env too; it never writes the adapter's launch files or starts a process.
    pub fn for_harness(
        req: &rhand_core::RunRequest,
        harness: &dyn rhand_core::Harness,
        spec: Option<&rhand_core::CommandSpec>,
    ) -> Result<Self, rhand_core::RhandError> {
        let mut scrub = Self::from_request(req);
        let sources = harness.secret_sources(req);
        let manifest = harness.manifest();
        let empty = rhand_core::CommandSpec::default();
        let spec = spec.unwrap_or(&empty);
        let env = crate::supervisor::child_env(&manifest, req, spec, "").env;
        scrub.add_env_values(&manifest.billing_sensitive_env, env.iter());
        for (k, v) in &spec.env_set {
            scrub.injected_env(k, v);
        }
        scrub.headers_in_args(&spec.args);
        for (k, v) in &env {
            let selected = manifest.billing_sensitive_env.contains(k)
                || sources.env.contains(k)
                || req.env.contains_key(k)
                || spec.env_set.contains_key(k)
                || req
                    .route
                    .as_ref()
                    .is_some_and(|r| r.env_set.contains_key(k));
            if selected {
                scrub.env_header(k, v);
            }
            if credential_env(k)
                && (manifest.billing_sensitive_env.contains(k) || spec.env_set.contains_key(k))
            {
                scrub.credential_with_mask(v, &format!("<redacted:{k}>"));
            }
            // URLs can carry credentials even when the env name is only an endpoint.
            if selected {
                scrub.url_credentials(v);
            }
        }
        for name in &sources.env {
            if let Some(value) = env.get(name) {
                if name.ends_with("_URL") || name.ends_with("_ENDPOINT") {
                    scrub.url_credentials(value);
                } else {
                    scrub.credential(value);
                }
            }
        }
        for path in &sources.config_files {
            let text = match std::fs::read_to_string(path) {
                Ok(text) => text,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => {
                    return Err(rhand_core::RhandError::Config(format!(
                    "cannot read credential configuration {}; check its permissions before running",
                    scrub.str(&path.display().to_string())
                )))
                }
            };
            let config: toml::Value = toml::from_str(&text).map_err(|_| {
                rhand_core::RhandError::Config(format!(
                    "cannot inspect credentials in {}; fix its invalid TOML before running",
                    scrub.str(&path.display().to_string())
                ))
            })?;
            scrub.config_credentials(&config, &env);
        }
        scrub.config_args(&req.extra_args, &sources.config_args, &env);
        scrub.config_args(&spec.args, &sources.config_args, &env);
        scrub.pairs.sort_by_key(|p| std::cmp::Reverse(p.0.len()));
        Ok(scrub)
    }

    fn config_args(
        &mut self,
        args: &[String],
        flags: &[String],
        env: &std::collections::BTreeMap<String, String>,
    ) {
        for (i, arg) in args.iter().enumerate() {
            for flag in flags {
                let assignment = if arg == flag {
                    args.get(i + 1).map(String::as_str)
                } else {
                    arg.strip_prefix(&format!("{flag}="))
                        .or_else(|| (flag.len() == 2).then(|| arg.strip_prefix(flag)).flatten())
                };
                if let Some(assignment) = assignment {
                    if let Ok(config) = toml::from_str::<toml::Value>(assignment) {
                        self.config_credentials(&config, env);
                    } else if let Some((key, value)) = assignment.split_once('=') {
                        // Codex accepts an unquoted override as a literal string too.
                        let value = toml::Value::String(value.to_string());
                        self.config_field(key.rsplit('.').next().unwrap_or(key), &value, env);
                        if key.contains(".http_headers.") {
                            self.header(value.as_str().unwrap());
                        }
                        if key.contains(".env_http_headers.") {
                            if let Some(v) = env.get(value.as_str().unwrap()) {
                                self.header(v);
                            }
                        }
                    }
                }
            }
        }
    }

    fn credential(&mut self, value: &str) {
        self.credential_with_mask(value, MASK);
    }

    pub(crate) fn credential_with_mask(&mut self, value: &str, mask: &str) {
        if value.is_empty() || value == MASK {
            return;
        }
        if let Some((_, current)) = self.credentials.iter_mut().find(|(v, _)| v == value) {
            if mask == MASK {
                *current = MASK.to_string();
            }
            return;
        }
        {
            self.credentials.push((value.to_string(), mask.to_string()));
            // Native JSON logs carry escapes; normalize neither the original stream nor answer.
            let quoted = serde_json::to_string(value).expect("a string serializes");
            let escaped = &quoted[1..quoted.len() - 1];
            if escaped != value {
                self.credentials
                    .push((escaped.to_string(), mask.to_string()));
            }
            self.credentials
                .sort_by_key(|p| std::cmp::Reverse(p.0.len()));
        }
    }

    fn header(&mut self, value: &str) {
        let value = value.trim();
        self.credential(value);
        if let Some((scheme, token)) = value.split_once(' ') {
            if ["bearer", "basic", "token", "apikey"]
                .iter()
                .any(|s| scheme.eq_ignore_ascii_case(s))
            {
                self.credential(token.trim());
            }
        }
    }

    fn header_input(&mut self, input: &str) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(input) {
            match value {
                serde_json::Value::Object(map) => {
                    for (name, value) in &map {
                        if let Some(value) = value.as_str() {
                            self.header_names.insert(name.clone());
                            self.header(value);
                        }
                    }
                    return;
                }
                serde_json::Value::Array(list) => {
                    for v in list.iter().filter_map(serde_json::Value::as_str) {
                        self.header_input(v);
                    }
                    return;
                }
                _ => {}
            }
        }
        for line in input.lines() {
            if let Some((name, value)) = line.split_once(':').or_else(|| line.split_once('=')) {
                self.header_names.insert(name.trim().to_string());
                self.header(value);
            }
        }
    }

    fn headers_in_args(&mut self, args: &[String]) {
        const FLAGS: &[&str] = &[
            "--header",
            "--headers",
            "--http-header",
            "--http-headers",
            "--custom-header",
            "--custom-headers",
            "-H",
        ];
        for (i, arg) in args.iter().enumerate() {
            for flag in [
                "--api-key",
                "--api_key",
                "--auth-token",
                "--access-token",
                "--token",
                "--password",
                "--bearer-token",
            ] {
                let value = if arg == flag {
                    args.get(i + 1).map(String::as_str)
                } else {
                    arg.strip_prefix(&format!("{flag}="))
                };
                if let Some(value) = value {
                    self.credential(value);
                }
            }
            for flag in ["--base-url", "--endpoint", "--url"] {
                let value = if arg == flag {
                    args.get(i + 1).map(String::as_str)
                } else {
                    arg.strip_prefix(&format!("{flag}="))
                };
                if let Some(value) = value {
                    self.url_credentials(value);
                }
            }
            for flag in FLAGS {
                if arg == flag {
                    if flag.ends_with("headers") {
                        for value in args.iter().skip(i + 1).take_while(|v| !v.starts_with('-')) {
                            self.header_input(value);
                        }
                    } else if let Some(value) = args.get(i + 1) {
                        self.header_input(value);
                    }
                } else if let Some(value) = arg.strip_prefix(&format!("{flag}=")) {
                    self.header_input(value);
                } else if *flag == "-H" {
                    if let Some(value) = arg.strip_prefix("-H") {
                        self.header_input(value);
                    }
                }
            }
        }
    }

    fn env_header(&mut self, name: &str, value: &str) {
        if header_env(name) {
            self.header_input(value);
        }
    }

    fn url_credentials(&mut self, value: &str) {
        if let Some((_, rest)) = value.split_once("://") {
            let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
            if let Some((userinfo, _)) = authority.rsplit_once('@') {
                self.credential(userinfo);
                if let Some((_, password)) = userinfo.split_once(':') {
                    self.credential(password);
                }
            }
            if let Some((_, query)) = rest.split_once('?') {
                for param in query.split(['&', '#']) {
                    if let Some((name, value)) = param.split_once('=') {
                        if is_param_name(name) {
                            self.credential(value);
                        }
                    }
                }
            }
        }
    }

    fn config_credentials(
        &mut self,
        value: &toml::Value,
        env: &std::collections::BTreeMap<String, String>,
    ) {
        if let Some(table) = value.as_table() {
            for (key, value) in table {
                self.config_field(key, value, env);
                self.config_credentials(value, env);
            }
        } else if let Some(array) = value.as_array() {
            for value in array {
                self.config_credentials(value, env);
            }
        }
    }

    fn config_field(
        &mut self,
        key: &str,
        value: &toml::Value,
        env: &std::collections::BTreeMap<String, String>,
    ) {
        match key {
            "http_headers" | "headers" => {
                if let Some(table) = value.as_table() {
                    for (name, value) in table {
                        if let Some(value) = value.as_str() {
                            self.header_names.insert(name.clone());
                            self.header(value);
                        }
                    }
                }
            }
            "env_http_headers" => {
                if let Some(table) = value.as_table() {
                    for (name, value) in table {
                        self.header_names.insert(name.clone());
                        if let Some(v) = value.as_str().and_then(|name| env.get(name)) {
                            self.header(v);
                        }
                    }
                }
            }
            "env_key" | "bearer_token_env_var" => {
                if let Some(v) = value.as_str().and_then(|name| env.get(name)) {
                    self.credential(v);
                }
            }
            "experimental_bearer_token"
            | "api_key"
            | "access_token"
            | "auth_token"
            | "password" => {
                if let Some(v) = value.as_str() {
                    self.credential(v);
                }
            }
            "base_url" | "endpoint" => {
                if let Some(v) = value.as_str() {
                    self.url_credentials(v);
                }
            }
            _ => {}
        }
    }

    /// Native delta fields keep possible secret prefixes in memory across records.
    /// Keys and known protocol tags remain structural; arbitrary payload values do not.
    pub fn native_line(
        &self,
        bytes: &[u8],
        pending: &mut std::collections::BTreeMap<String, String>,
    ) -> Vec<u8> {
        if self.is_empty() {
            return self.bytes(bytes).into_owned();
        }
        let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
            return self.bytes(bytes).into_owned();
        };
        let original = value.clone();
        let tag = value
            .get("payload_type")
            .or_else(|| value.get("type"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let delta = tag.contains("delta")
            || value.get("delta").and_then(serde_json::Value::as_bool) == Some(true)
            || value
                .pointer("/event/type")
                .and_then(serde_json::Value::as_str)
                == Some("content_block_delta")
            || value
                .get("method")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|s| s.to_ascii_lowercase().contains("delta"))
            || (tag == "assistant"
                && value.get("timestamp_ms").is_some()
                && value.get("model_call_id").is_none());
        let terminal = tag.starts_with("run.terminal.")
            || matches!(
                tag,
                "result"
                    | "turn.completed"
                    | "turn.failed"
                    | "response.completed"
                    | "response.failed"
            );
        if delta {
            self.native_delta_fields(&mut value, "", pending);
        }
        if terminal {
            pending.clear();
        }
        self.native_json(&mut value, true);
        if value == original {
            return bytes.to_vec();
        }
        let mut output = serde_json::to_vec(&value).expect("JSON value serializes");
        if bytes.last() == Some(&b'\n') {
            output.push(b'\n');
        }
        output
    }

    fn native_delta_fields(
        &self,
        value: &mut serde_json::Value,
        path: &str,
        pending: &mut std::collections::BTreeMap<String, String>,
    ) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, value) in map {
                    let child = format!("{path}/{key}");
                    if matches!(key.as_str(), "text" | "delta" | "content") {
                        if let Some(text) = value.as_str() {
                            *value = serde_json::Value::String(self.credential_delta(
                                pending.entry(child).or_default(),
                                text,
                                false,
                            ));
                            continue;
                        }
                    }
                    self.native_delta_fields(value, &child, pending);
                }
            }
            serde_json::Value::Array(array) => {
                for (index, value) in array.iter_mut().enumerate() {
                    self.native_delta_fields(value, &format!("{path}/{index}"), pending);
                }
            }
            _ => {}
        }
    }

    /// Known credentials have no answer-text or minimum-length exemption.
    pub fn credential_str(&self, input: &str) -> String {
        replace_pairs(input, &self.credentials, &self.header_names)
    }

    pub fn credential_json(&self, value: &mut serde_json::Value) {
        match value {
            serde_json::Value::String(s) => *s = self.credential_str(s),
            serde_json::Value::Array(a) => a.iter_mut().for_each(|v| self.credential_json(v)),
            serde_json::Value::Object(o) => o.values_mut().for_each(|v| self.credential_json(v)),
            _ => {}
        }
    }

    fn native_json(&self, value: &mut serde_json::Value, protocol: bool) {
        match value {
            serde_json::Value::Object(map) => {
                let ty = map
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_string();
                for (key, value) in map {
                    let fixed = protocol
                        && matches!(
                            key.as_str(),
                            "kind" | "type" | "status" | "role" | "schema" | "payload_type"
                        )
                        && value.as_str().is_some_and(|s| {
                            matches!(
                                s,
                                "run.lifecycle.started"
                                    | "run.model.configured"
                                    | "run.output.delta"
                                    | "run.usage"
                                    | "run.terminal.completed"
                                    | "run.terminal.failed"
                                    | "run.terminal.cancelled"
                                    | "runtime.command.accepted"
                                    | "session.run.linked"
                                    | "session.workspace_branch.observed"
                                    | "task.lifecycle.accepted"
                                    | "task.lifecycle.cancelled"
                                    | "task.lifecycle.completed"
                                    | "task.lifecycle.failed"
                                    | "task.lifecycle.proposed"
                                    | "task.lifecycle.scheduled"
                                    | "task.lifecycle.side_effect_intent"
                                    | "task.lifecycle.started"
                                    | "task.lifecycle.status"
                                    | "task.stream.linked"
                                    | "tool.execution.started"
                                    | "turn.input.user"
                                    | "thread.started"
                                    | "turn.started"
                                    | "turn.completed"
                                    | "turn.failed"
                                    | "item.started"
                                    | "item.updated"
                                    | "item.completed"
                                    | "agent_message"
                                    | "reasoning"
                                    | "text"
                                    | "text_delta"
                                    | "thinking"
                                    | "thinking_delta"
                                    | "input_json_delta"
                                    | "assistant"
                                    | "user"
                                    | "system"
                                    | "tool"
                                    | "tool_use"
                                    | "tool_result"
                                    | "native"
                                    | "read-only"
                                    | "workspace-write"
                                    | "yolo"
                                    | "succeeded"
                                    | "failed"
                                    | "cancelled"
                                    | "timed_out"
                                    | "success"
                                    | "error"
                                    | "init"
                                    | "result"
                                    | "message"
                                    | "stream_event"
                                    | "message_start"
                                    | "message_delta"
                                    | "message_stop"
                                    | "content_block_start"
                                    | "content_block_delta"
                                    | "content_block_stop"
                            )
                        });
                    if fixed {
                        continue;
                    }
                    let nested_protocol = protocol
                        && ((key == "event" && ty == "stream_event")
                            || (key == "delta" && ty == "content_block_delta")
                            || (key == "message"
                                && matches!(ty.as_str(), "assistant" | "user" | "message_start"))
                            || (key == "content" && !ty.is_empty())
                            || (key == "item" && ty.starts_with("item.")));
                    self.native_json(value, nested_protocol);
                }
            }
            serde_json::Value::Array(array) => {
                array.iter_mut().for_each(|v| self.native_json(v, protocol))
            }
            serde_json::Value::String(s) => *s = self.str(s),
            _ => {}
        }
    }

    fn launch_document(&self, input: &str) -> String {
        if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(input) {
            let original = value.clone();
            self.json(&mut value);
            if value == original {
                return input.to_string();
            }
            let mut output = serde_json::to_string(&value).expect("JSON value serializes");
            if input.ends_with('\n') {
                output.push('\n');
            }
            output
        } else {
            self.str(input)
        }
    }

    pub fn typed<T: serde::Serialize + serde::de::DeserializeOwned>(
        &self,
        input: &T,
        fixed: &[&str],
        credentials_only: bool,
    ) -> Result<T, serde_json::Error> {
        let original = serde_json::to_value(input)?;
        let mut value = original.clone();
        if credentials_only {
            self.credential_json(&mut value);
        } else {
            self.json(&mut value);
        }
        // Preserve enum/protocol constants, including with a one-character credential.
        for path in fixed {
            if let (Some(source), Some(target)) = (original.pointer(path), value.pointer_mut(path))
            {
                *target = source.clone();
            }
        }
        serde_json::from_value(value)
    }

    /// Hold only a possible credential prefix across streamed assistant deltas.
    pub fn credential_delta(&self, pending: &mut String, text: &str, end: bool) -> String {
        pending.push_str(text);
        let mut output = String::new();
        let mut i = 0;
        while i < pending.len() {
            let rest = &pending[i..];
            // Longest first: a partial match can still outrank a complete shorter one.
            if let Some((value, mask)) = self
                .credentials
                .iter()
                .find(|(v, _)| rest.starts_with(v) || v.starts_with(rest))
            {
                if rest.len() >= value.len() {
                    output.push_str(mask);
                    i += value.len();
                    continue;
                }
                if end {
                    output.push_str(MASK);
                    i = pending.len();
                }
                break;
            } else {
                let c = rest.chars().next().expect("nonempty suffix");
                output.push(c);
                i += c.len_utf8();
            }
        }
        pending.drain(..i);
        output
    }

    pub(crate) fn protect_launch_files(
        &self,
        spec: &mut rhand_core::CommandSpec,
    ) -> std::io::Result<Vec<std::fs::File>> {
        use std::io::{Seek, Write};
        use std::os::fd::{AsRawFd, FromRawFd};
        let mut inputs = Vec::new();
        for (path, content) in &mut spec.files {
            let redacted = self.launch_document(content);
            if redacted == *content {
                continue;
            }
            let fd = unsafe {
                libc::memfd_create(
                    c"rhand-private-input".as_ptr(),
                    libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
                )
            };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let mut input = unsafe { std::fs::File::from_raw_fd(fd) };
            if unsafe { libc::fchmod(input.as_raw_fd(), 0o600) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            input.write_all(content.as_bytes())?;
            input.rewind()?;
            if unsafe {
                libc::fcntl(
                    input.as_raw_fd(),
                    libc::F_ADD_SEALS,
                    libc::F_SEAL_WRITE
                        | libc::F_SEAL_GROW
                        | libc::F_SEAL_SHRINK
                        | libc::F_SEAL_SEAL,
                )
            } < 0
            {
                return Err(std::io::Error::last_os_error());
            }
            let source = path.to_string_lossy();
            let native = format!("/proc/{}/fd/{}", std::process::id(), input.as_raw_fd());
            for arg in &mut spec.args {
                *arg = arg.replace(source.as_ref(), &native);
            }
            *content = redacted;
            inputs.push(input);
        }
        Ok(inputs)
    }

    pub fn request(&self, req: &rhand_core::RunRequest) -> rhand_core::RunRequest {
        let mut req = req.clone();
        for (name, value) in req
            .route
            .iter_mut()
            .flat_map(|r| r.env_set.iter_mut())
            .chain(req.env.iter_mut())
        {
            *value = if header_env(name) {
                self.credential_str(value)
            } else {
                MASK.to_string()
            };
        }
        self.typed(
            &req,
            &[
                "/perms",
                "/require_billing",
                "/route/billing",
                "/harness",
                "/cwd",
                "/route/name",
                "/route/env_unset",
                "/preset",
                "/persona/name",
                "/persona/source",
            ],
            true,
        )
        .expect("redacted RunRequest retains its shape")
    }

    /// Also scrub the values of `names` (the harness's billing-sensitive env)
    /// present in the child's effective env, ambient or injected.
    pub fn add_env_values<'a>(
        &mut self,
        names: &[String],
        env: impl IntoIterator<Item = (&'a String, &'a String)>,
    ) {
        for (k, v) in env {
            if names.contains(k) {
                self.injected_env(k, v);
            }
        }
    }

    fn injected_env(&mut self, name: &str, value: &str) {
        if header_env(name) || value.len() < SCRUB_MIN_LEN {
            return;
        }
        // Serialized stdin frames and non-JSON diagnostics need wire-value masking too.
        let quoted = serde_json::to_string(value).expect("a string serializes");
        for value in [value, &quoted[1..quoted.len() - 1]] {
            if !self.pairs.iter().any(|(v, _)| v == value) {
                self.pairs
                    .push((value.to_owned(), format!("<redacted:{name}>")));
            }
        }
        self.pairs.sort_by_key(|p| std::cmp::Reverse(p.0.len()));
    }
    pub fn has_credentials(&self) -> bool {
        !self.credentials.is_empty()
    }

    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty() && self.credentials.is_empty()
    }
    pub fn str(&self, s: &str) -> String {
        replace_pairs(&self.credential_str(s), &self.pairs, &self.header_names)
    }
    /// Keep a suffix until the next piece so a value spanning the line cap cannot leak.
    pub fn chunk(&self, pending: &mut Vec<u8>, bytes: &[u8], end: bool) -> Vec<u8> {
        pending.extend_from_slice(bytes);
        let longest = self
            .credentials
            .iter()
            .chain(&self.pairs)
            .map(|(v, _)| v.len())
            .max()
            .unwrap_or(1);
        let stop = if end {
            pending.len()
        } else {
            pending.len().saturating_sub(longest - 1)
        };
        let mut output = Vec::new();
        let mut i = 0;
        while i < stop {
            if let Some(len) = header_name_len(&pending[i..], &self.header_names) {
                output.extend_from_slice(&pending[i..i + len]);
                i += len;
                continue;
            }
            if let Some(mask) = std::iter::once(MASK)
                .chain(
                    self.credentials
                        .iter()
                        .chain(&self.pairs)
                        .map(|(_, p)| p.as_str()),
                )
                .find(|mask| pending[i..].starts_with(mask.as_bytes()))
            {
                output.extend_from_slice(mask.as_bytes());
                i += mask.len();
                continue;
            }
            if let Some((value, mask)) = self
                .credentials
                .iter()
                .chain(&self.pairs)
                .find(|(v, _)| pending[i..].starts_with(v.as_bytes()))
            {
                output.extend_from_slice(mask.as_bytes());
                i += value.len();
            } else {
                output.push(pending[i]);
                i += 1;
            }
        }
        pending.drain(..i);
        output
    }

    pub fn bytes<'a>(&self, bytes: &'a [u8]) -> std::borrow::Cow<'a, [u8]> {
        if self.is_empty() {
            return std::borrow::Cow::Borrowed(bytes);
        }
        std::borrow::Cow::Owned(self.chunk(&mut Vec::new(), bytes, true))
    }
    /// Scrub every string inside a JSON value in place.
    pub fn json(&self, v: &mut serde_json::Value) {
        match v {
            serde_json::Value::String(s) => *s = self.str(s),
            serde_json::Value::Array(a) => a.iter_mut().for_each(|x| self.json(x)),
            serde_json::Value::Object(o) => o.values_mut().for_each(|x| self.json(x)),
            _ => {}
        }
    }
}

/// Presets expose native argv; reuse request-local credential discovery for listing surfaces.
pub fn redacted_presets(
    config: &rhand_config::Config,
) -> Result<std::collections::BTreeMap<String, rhand_config::Preset>, rhand_core::RhandError> {
    let mut presets = config.presets.clone();
    for preset in presets.values_mut() {
        let req = rhand_core::RunRequest {
            extra_args: preset.extra_args.clone(),
            ..Default::default()
        };
        let scrub = Scrubber::from_request(&req);
        *preset = scrub.typed(preset, &["/perms", "/require_billing"], true)?;
    }
    Ok(presets)
}
