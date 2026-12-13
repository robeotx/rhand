//! `rhand list harnesses|presets|models|routes|personas [--json]`.

use crate::cli::ListWhat;
use crate::context::{self, StatusBinaryError};
use crate::exit::{self, CliError, CliResult};
use crate::render::{self, REDACTED};
use rhand_config::Config;
use rhand_core::Registry;
use serde_json::{json, Value};

fn opt(s: &Option<String>) -> &str {
    s.as_deref().unwrap_or("-")
}

pub fn list(config: &Config, reg: &Registry, what: ListWhat, as_json: bool) -> CliResult {
    match what {
        ListWhat::Harnesses => {
            let ms: Vec<_> = reg
                .all()
                .iter()
                .map(|h| h.manifest())
                .filter(|m| !context::is_retired_harness(&m.id))
                .collect();
            if as_json {
                // Manifest fields plus `installed` (binary resolvable from here).
                let v: Vec<Value> = ms
                    .iter()
                    .map(|m| {
                        let mut v = serde_json::to_value(m).unwrap_or(Value::Null);
                        if let Value::Object(o) = &mut v {
                            let resolved = context::resolve_status_binary(m);
                            o.insert("installed".into(), json!(resolved.is_ok()));
                            if let Err(StatusBinaryError::MuseSelection(message)) = resolved {
                                o.insert("binary_error".into(), json!(message));
                            }
                        }
                        v
                    })
                    .collect();
                render::print_line(&v)?;
            } else {
                for m in ms {
                    let efforts = if m.efforts.is_empty() {
                        "-".to_string()
                    } else {
                        m.efforts.join(",")
                    };
                    let resolved = context::resolve_status_binary(&m);
                    let installed = resolved.is_ok();
                    let binary = if matches!(&resolved, Err(StatusBinaryError::Lookup(_)))
                        && !m.binary_env.is_empty()
                    {
                        std::env::var_os(&m.binary_env)
                            .filter(|v| !v.is_empty())
                            .map(|v| format!("${}={} (missing)", m.binary_env, v.to_string_lossy()))
                            .unwrap_or_else(|| m.default_binary.clone())
                    } else {
                        m.default_binary.clone()
                    };
                    let diagnostic = match resolved {
                        Err(StatusBinaryError::MuseSelection(message)) => format!(" | {message}"),
                        _ => String::new(),
                    };
                    println!(
                        "{:<10} installed={installed:<5} {} (binary: {}, override: ${}, efforts: {efforts}){diagnostic}",
                        m.id, m.display_name, binary, m.binary_env
                    );
                }
                println!("# declare your own CLI: rhand list harnesses --template");
            }
        }
        ListWhat::Presets => {
            let presets = rhand_runtime::redact::redacted_presets(config)?;
            if as_json {
                render::print_line(&presets)?;
            } else {
                for (name, p) in &presets {
                    if p.retired.is_some() {
                        continue;
                    }
                    let simple = rhand_config::Preset {
                        description: p.description.clone(),
                        harness: p.harness.clone(),
                        model: p.model.clone(),
                        effort: p.effort.clone(),
                        perms: p.perms,
                        ..Default::default()
                    };
                    let prefer = if *p == simple {
                        p.model
                            .as_ref()
                            .map(|model| {
                                let mut flags = format!(" | prefer: -m {model}");
                                if let Some(effort) = &p.effort {
                                    flags.push_str(&format!(" -e {effort}"));
                                }
                                let perms = p.perms.or(config.defaults.perms).unwrap_or_default();
                                flags.push_str(&format!(
                                    " --perms {}",
                                    serde_json::to_value(perms).unwrap().as_str().unwrap()
                                ));
                                if let Some(harness) = &p.harness {
                                    if config
                                        .models
                                        .get(model)
                                        .is_none_or(|alias| &alias.harness != harness)
                                    {
                                        flags.push_str(&format!(" -H {harness}"));
                                    }
                                }
                                flags
                            })
                            .unwrap_or_default()
                    } else {
                        String::new()
                    };
                    println!(
                        "{name:<20} harness={} model={} effort={} {}{prefer}",
                        opt(&p.harness),
                        opt(&p.model),
                        opt(&p.effort),
                        p.description.as_deref().unwrap_or("")
                    );
                }
            }
        }
        ListWhat::Models => {
            if as_json {
                render::print_line(&config.models)?;
            } else {
                for (name, m) in &config.models {
                    if m.retired.is_some() {
                        continue;
                    }
                    println!(
                        "{name:<20} {}:{} {}",
                        m.harness,
                        m.id,
                        m.description.as_deref().unwrap_or("")
                    );
                }
            }
        }
        ListWhat::Routes => {
            if as_json {
                render::print_line(&redacted_routes(config))?;
            } else {
                for (name, r) in &config.routes {
                    if r.retired.is_some() {
                        continue;
                    }
                    let keys: Vec<&str> = r.env.keys().map(String::as_str).collect();
                    let mut extras = Vec::new();
                    if r.harness.as_deref() == Some("api") {
                        extras.push(format!("| use: rhand call --provider {name}"));
                    }
                    if let Some(model) = &r.model {
                        extras.push(format!("model={model}"));
                    }
                    if !r.env_files.is_empty() {
                        let pairs: Vec<String> = r
                            .env_files
                            .iter()
                            .map(|(k, p)| format!("{k}={p}"))
                            .collect();
                        extras.push(format!("env_files=[{}]", pairs.join(",")));
                    }
                    if let Some(models) = &r.models {
                        extras.push(format!("models=[{}]", models.join(",")));
                    }
                    if let Some(exp) = &r.expires_at {
                        extras.push(format!("expires_at={exp}"));
                    }
                    if let Some(desc) = r.description.as_deref().filter(|d| !d.is_empty()) {
                        extras.push(desc.to_string());
                    }
                    let tail = if extras.is_empty() {
                        String::new()
                    } else {
                        format!(" {}", extras.join(" "))
                    };
                    println!(
                        "{name:<20} harness={} billing={} env=[{}] unset=[{}]{tail}",
                        opt(&r.harness),
                        serde_json::to_value(r.billing)
                            .ok()
                            .and_then(|v| v.as_str().map(str::to_string))
                            .unwrap_or_default(),
                        keys.join(","),
                        r.env_unset.join(","),
                    );
                }
            }
        }
        ListWhat::Roles => {
            let roles = config.list_roles()?;
            if as_json {
                render::print_line(&json!({"schema": "rhand.roles/v1", "roles": roles}))?;
            } else {
                for (name, role) in roles {
                    let floor = role
                        .memory_floor_mib
                        .map_or("-".into(), |mib| mib.to_string());
                    println!(
                        "{} preset={} model={} harness={} effort={} context_ceiling={} reserve_tokens={} on_ceiling=advise memory_floor_mib={floor} (metadata only) ceiling_source={}",
                        name.escape_debug(), opt(&role.preset).escape_debug(), opt(&role.model).escape_debug(),
                        opt(&role.harness).escape_debug(), opt(&role.effort).escape_debug(),
                        role.context_ceiling, role.reserve_tokens, role.ceiling_source.escape_debug(),
                    );
                }
            }
        }
        ListWhat::Personas => {
            let ps = config.list_personas();
            if as_json {
                let v: Vec<Value> = ps
                    .iter()
                    .map(|(n, p)| json!({"name": n, "path": p}))
                    .collect();
                render::print_line(&v)?;
            } else {
                for (n, p) in ps {
                    println!("{n:<20} {}", p.display());
                }
            }
        }
    }
    Ok(exit::SUCCEEDED)
}

/// `rhand list harnesses --template`: every key rhand-generic accepts (its `GenericSpec`, including the hosted-mode `home` table), commented.
pub const HARNESS_TEMPLATE: &str = r#"# Declared harness template: run any CLI agent through rhand without writing Rust.
# Put this in $RHAND_CONFIG, or ~/.config/rhand/config.toml (or a trusted ./.rhand.toml).
# Rename <id> (here "mycli"); then: rhand describe -H mycli "hi"  (shows the exact command, runs nothing)
# Unknown keys are rejected, so a typo fails loudly. Only `bin` is always required.

[harnesses.mycli]
display_name = "My CLI"            # label in `rhand list harnesses`
bin = "mycli"                      # REQUIRED: PATH name or path; override at runtime with RHAND_MYCLI_BIN
args = ["run"]                     # base args, always passed first

# How the prompt reaches the CLI:
#   "stdin" (default): written to the child's stdin.
#   "arg": replaces "{prompt}" inside any element of `args`; if none has it, appended as the last arg.
prompt = "stdin"

# Optional flag templates, appended only when the caller sets the value.
# A value set without its template fails loudly (unsupported), never silently ignored.
model_args = ["--model", "{model}"]
# efforts = ["low", "high"]        # allowed effort names (empty = any)
# effort_args = ["--effort", "{effort}"]

# persona = "unsupported"          # default; "prefix" prepends the persona text to the prompt (a prompt hack, not a system prompt)

# Output parsing:
#   "text" (default): the whole stdout is the final text.
#   "json": stdout is one JSON document.  "jsonl": one JSON object per line (last line with text wins).
output = "text"
# text_pointer = "/result"         # JSON pointer to the final text; REQUIRED for json/jsonl

# Success evidence. REQUIRED for output = "text":
#   "exit_code": exit status 0 is accepted as success (opt-in; every result carries a warning saying so).
#   "json_pointer": json/jsonl only; success_pointer (optionally == success_equals) must match a stdout line.
success = "exit_code"
# success_pointer = "/type"        # with json_pointer: pointer that must match on some line
# success_equals = "result"        # with json_pointer: value it must equal (omit = exists, not null/false)
# error_pointer = "/is_error"      # with json_pointer: true at this pointer on the matched line = failed
# session_id_pointer = "/session_id"  # json/jsonl: native session id
# model_pointer = "/model"         # json/jsonl: fills model.served

# billing_sensitive_env = ["MYCLI_API_KEY"]  # ambient vars reported as billing/route conflicts
version_args = ["--version"]       # for `rhand doctor`

# Tables go last (TOML: keys after a [table] header belong to that table).
# Permission postures -> args. A requested posture missing here fails loudly; "native" adds nothing.
# [harnesses.mycli.perms]
# read-only = ["--read-only"]
# workspace-write = ["--allow-edits"]
# yolo = ["--yes"]

# [harnesses.mycli.env]            # env vars set on the child
# MYCLI_COLOR = "0"

# Hosted mode (RHAND_HOST): where this CLI keeps its state and login. Omit it and a hosted run
# is labelled unverified, never isolated. Locator kinds: config, data, sessions, auth_file.
# [harnesses.mycli.home]
# auth_env = ["MYCLI_API_KEY"]     # non-empty value = an auth path without a stored login
# login_args = ["login"]           # `rhand login mycli`; [] runs the bare binary; omit = no login command
# status_args = ["status"]         # exit 0 = logged in; omit = no status command
# preflight = false                # true: refuse before spawn when no auth path applies
# [[harnesses.mycli.home.locators]]
# kind = "auth_file"
# under_home = ".mycli/auth.json"  # default under $HOME (also the personal anchor)
# depth = 0                        # levels scanned for symlinks; 0 = a file
# env = [{ var = "MYCLI_HOME", under = "auth.json" }]  # relocation variables, first set one wins

# Mailbox on a declared harness: requires prompt = "stdin" and output = "jsonl".
# Standalone sh + jq echo demo: copy and uncomment this block into your config.
# It stays busy until text "done"; receipts and text are separate from its idle marker.
# BEGIN mailbox example
# [harnesses.mailbox-demo]
# bin = "sh"
# args = ["-c", '''
# while IFS= read -r line; do
#   printf '%s\n' "$line" | jq -c '{received: .id, text: .text}'
#   if [ "$(printf '%s\n' "$line" | jq -r .text)" = done ]; then
#     printf '{"state":"idle"}\n'
#   fi
# done
# ''']
# prompt = "stdin"
# output = "jsonl"
# text_pointer = "/text"
# [harnesses.mailbox-demo.mailbox]
# receipt_pointer = "/received"    # stdout string echoing the stdin frame id = consumed
# idle_pointer = "/state"          # stdout idle marker (must differ from receipt_pointer)
# idle_equals = "idle"             # optional: omit = present, neither null nor false
# steer = true                     # default false; true accepts messages mid-turn
# END mailbox example
# ID=$(rhand run -H mailbox-demo --mailbox --detach "start")
# rhand send "$ID" "first"
# rhand send "$ID" "done"
# rhand wait "$ID" --timeout 10
# rhand inbox "$ID" --json

# Not available to declared harnesses: output_schema, resume, usage/cost, billing evidence,
# session reader. Held JSONL runs emit text and mailbox events; other runs have no live events.
"#;

pub fn template(what: ListWhat) -> CliResult {
    if what != ListWhat::Harnesses {
        return Err(CliError::usage(
            "--template only applies to `rhand list harnesses --template`.",
        ));
    }
    const PERSONAL: &str =
        "# Put this in $RHAND_CONFIG, or ~/.config/rhand/config.toml (or a trusted ./.rhand.toml).";
    const HOSTED: &str = "# Put this in the host file's `config` file (hosted mode has no personal config; the host file needs a `config = \"/abs/path\"` key).";
    if rhand_runtime::host::active().is_some() {
        print!("{}", HARNESS_TEMPLATE.replacen(PERSONAL, HOSTED, 1));
    } else {
        print!("{HARNESS_TEMPLATE}");
    }
    Ok(exit::SUCCEEDED)
}

/// Route env values may be literal secrets in a user's config: show keys only.
pub fn redacted_routes(config: &Config) -> Value {
    let mut routes = config.routes.clone();
    for r in routes.values_mut() {
        for v in r.env.values_mut() {
            *v = REDACTED.to_string();
        }
    }
    serde_json::to_value(routes).unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhand_config::RouteSpec;

    #[test]
    fn template_parses_as_a_valid_declared_harness() {
        let v: toml::Value = toml::from_str(HARNESS_TEMPLATE).expect("template is TOML");
        let spec = serde_json::to_value(&v["harnesses"]["mycli"]).unwrap();
        rhand_generic::Generic::from_spec("mycli", &spec)
            .unwrap_or_else(|e| panic!("template rejected: {e}"));
    }

    #[test]
    fn template_names_every_generic_spec_key() {
        for key in [
            "display_name",
            "bin",
            "args",
            "prompt",
            "model_args",
            "efforts",
            "effort_args",
            "perms",
            "persona",
            "output",
            "text_pointer",
            "success",
            "success_pointer",
            "success_equals",
            "error_pointer",
            "session_id_pointer",
            "model_pointer",
            "env",
            "billing_sensitive_env",
            "version_args",
            "home",
        ] {
            let as_key = format!("{key} =");
            let as_table = format!("[harnesses.mycli.{key}]");
            assert!(
                HARNESS_TEMPLATE.contains(&as_key) || HARNESS_TEMPLATE.contains(&as_table),
                "template lacks {key}"
            );
        }
        // Uncommenting every optional line still yields valid TOML with the tables last.
        let all: String = HARNESS_TEMPLATE
            .split("# BEGIN mailbox example")
            .next()
            .unwrap()
            .lines()
            .map(|l| match l.strip_prefix("# ") {
                Some(r)
                    if r.starts_with('[')
                        || r.split_once(" = ").is_some_and(|(k, _)| !k.contains(' ')) =>
                {
                    r
                }
                _ => l,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let v: toml::Value =
            toml::from_str(&all).unwrap_or_else(|e| panic!("uncommented template: {e}\n{all}"));
        assert!(v["harnesses"]["mycli"]["perms"]["yolo"].is_array());
        assert!(v["harnesses"]["mycli"]["error_pointer"].is_str());
        // The hosted-mode `home` table is a valid HarnessHome (deny_unknown_fields).
        let home = serde_json::to_value(&v["harnesses"]["mycli"]["home"]).unwrap();
        let home: rhand_core::HarnessHome =
            serde_json::from_value(home).unwrap_or_else(|e| panic!("template home: {e}"));
        assert_eq!(home.locators[0].kind, rhand_core::LocatorKind::AuthFile);
        for key in ["receipt_pointer", "idle_pointer", "idle_equals", "steer"] {
            assert!(HARNESS_TEMPLATE.contains(&format!("# {key} =")));
        }
    }

    #[test]
    fn routes_json_redacts_env_values() {
        let mut c = Config::default();
        let mut r = RouteSpec::default();
        r.env
            .insert("ANTHROPIC_AUTH_TOKEN".into(), "sk-live".into());
        r.env_files
            .insert("PROVIDER_API_KEY".into(), "~/.secrets/provider.key".into());
        r.models = Some(vec!["example-model-1".into()]);
        r.expires_at = Some("2026-12-31T23:59:59Z".into());
        c.routes.insert("kimi".into(), r);
        let v = redacted_routes(&c);
        let s = v.to_string();
        assert!(
            s.contains("ANTHROPIC_AUTH_TOKEN") && !s.contains("sk-live"),
            "{s}"
        );
        assert_eq!(
            v["kimi"]["env_files"]["PROVIDER_API_KEY"],
            "~/.secrets/provider.key"
        );
        assert_eq!(v["kimi"]["models"], json!(["example-model-1"]));
        assert_eq!(v["kimi"]["expires_at"], "2026-12-31T23:59:59Z");
    }
}
