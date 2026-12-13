//! Process-wide setup: config, harness registry, run store, binary lookup.

use crate::exit::{CliError, CliResult};
pub(crate) use rhand_config::is_retired_harness;
use rhand_config::Config;
use rhand_core::{HarnessManifest, Registry};
use rhand_runtime::{App, RunStore};
use std::path::PathBuf;
use std::sync::Arc;

/// Built-ins then declared overrides, except the policy-pinned agy/gemini IDs and binaries.
pub fn build_registry(config: &Config) -> CliResult<Registry> {
    let mut reg = Registry::new();
    reg.register(Arc::new(rhand_claude::Claude));
    reg.register(Arc::new(rhand_codex::Codex));
    reg.register(Arc::new(rhand_agy::Agy));
    reg.register(Arc::new(rhand_gemini::Gemini));
    reg.register(Arc::new(rhand_api::Api));
    reg.register(Arc::new(rhand_cursor::Cursor));
    reg.register(Arc::new(rhand_muse::Muse));
    for (id, spec) in &config.harnesses {
        let bin = spec.get("bin").and_then(|v| v.as_str()).unwrap_or("");
        let basename = std::path::Path::new(bin)
            .file_name()
            .and_then(|n| n.to_str());
        if matches!(id.as_str(), "agy" | "gemini") || matches!(basename, Some("agy" | "gemini")) {
            let source = config
                .harness_sources
                .get(id)
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| sources_hint(config));
            return Err(CliError::usage(format!(
                "config: [harnesses.{id}] in {source} is refused: Gemini agents require native agy ACP; declared harnesses cannot speak ACP. Delete the [harnesses.{id}] table from {source}, then use -m carbon|hydrogen|neon or -H agy with --perms yolo"
            )));
        }
        let g = rhand_generic::Generic::from_spec(id, spec).map_err(|e| {
            CliError::usage(format!(
                "config: [harnesses.{id}] is invalid: {}. Fix that table in {} (or remove it).",
                crate::exit::teach(&e.to_string()),
                sources_hint(config)
            ))
        })?;
        reg.register(Arc::new(g));
    }
    Ok(reg)
}

fn sources_hint(config: &Config) -> String {
    if config.sources.is_empty() {
        "your rhand config".to_string()
    } else {
        config
            .sources
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Load config and print its notices (e.g. an ignored untrusted project file) to stderr,
/// once per process.
pub fn load_config() -> CliResult<Config> {
    let config = Config::load().map_err(|e| {
        CliError::usage(format!(
            "{e}. Fix the config file (RHAND_CONFIG, ~/.config/rhand/config.toml, or ./.rhand.toml), or set RHAND_NO_USER_CONFIG=1 to use built-ins only."
        ))
    })?;
    static PRINTED: std::sync::Once = std::sync::Once::new();
    PRINTED.call_once(|| {
        for n in &config.notices {
            eprintln!("rhand: notice: {n}");
        }
    });
    Ok(config)
}

pub fn load() -> CliResult<(Config, Registry)> {
    let config = load_config()?;
    let registry = build_registry(&config)?;
    validate_hosted(&registry)?;
    Ok((config, registry))
}

/// Hosted mode: guard every locator of every registered harness (DESIGN §3.6, §16.2b). Every
/// path that builds a registry calls this; an error is exit 2 with no fallback.
pub fn validate_hosted(registry: &Registry) -> CliResult<()> {
    rhand_runtime::host::validate_registry(registry).map_err(CliError::usage)
}

pub fn app() -> CliResult<App> {
    let (config, registry) = load()?;
    let store = RunStore::open_default().map_err(|e| {
        CliError::failed(format!(
            "cannot open the run store: {e}. Set RHAND_HOME to a writable directory."
        ))
    })?;
    Ok(App::new(registry, config, store))
}

pub enum StatusBinaryError {
    Lookup(String),
    MuseSelection(String),
}

/// Check availability using the same lookup and Muse pinning as launch admission.
pub fn resolve_status_binary(m: &HarnessManifest) -> Result<PathBuf, StatusBinaryError> {
    let binary = rhand_runtime::resolve_binary(m).map_err(StatusBinaryError::Lookup)?;
    if m.id == "muse" {
        rhand_muse::sandbox::resolve_binary(&binary)
            .map_err(|error| StatusBinaryError::MuseSelection(error.to_string()))
    } else {
        Ok(binary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhand_core::{session_env, CommandSpec, LaunchContext, Perms, RunRequest};

    #[test]
    fn every_builtin_launch_unsets_all_caller_session_markers() {
        let registry = build_registry(&Config::default()).unwrap();
        let ctx = LaunchContext {
            binary: "/bin/sh".into(),
            run_dir: "/run/rhand-test".into(),
        };
        let session_markers = session_env::unset();
        for harness in registry.all() {
            let id = harness.id();
            let req = RunRequest {
                harness: id.clone(),
                prompt: "test".into(),
                model: (id == "api").then(|| "gpt-6-luna".into()),
                perms: if id == "agy" {
                    Perms::Yolo
                } else {
                    Perms::Native
                },
                ..Default::default()
            };
            let check = |transport: &str, spec: CommandSpec| {
                for name in &session_markers {
                    assert!(
                        spec.env_unset.contains(name),
                        "{id} {transport} must unset {name}"
                    );
                }
            };
            check("command", harness.command(&req, &ctx).unwrap());
            if harness.held_caps().is_some() {
                check("held command", harness.held_command(&req, &ctx).unwrap());
            }
        }
    }
}
