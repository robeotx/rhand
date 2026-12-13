use crate::{cfg_err, list_or_none, Config};
use rhand_core::{Billing, Perms, RhandError};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

const DEFAULT_RESERVE: u64 = 50_000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OnCeiling {
    #[default]
    Advise,
}

impl<'de> Deserialize<'de> for OnCeiling {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        match String::deserialize(input)?.as_str() {
            "advise" => Ok(Self::Advise),
            "roll" | "stop" => Err(Error::custom("on_ceiling supports only advise")),
            unknown => Err(Error::unknown_variant(unknown, &["advise"])),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleSpec {
    pub preset: Option<String>,
    pub model: Option<String>,
    pub harness: Option<String>,
    pub effort: Option<String>,
    pub perms: Option<Perms>,
    pub route: Option<String>,
    pub timeout_secs: Option<u64>,
    pub first_event_timeout_secs: Option<u64>,
    pub idle_timeout_secs: Option<u64>,
    pub require_billing: Option<Billing>,
    context_ceiling: Option<u64>,
    reserve_tokens: Option<u64>,
    #[serde(default)]
    on_ceiling: OnCeiling,
    memory_floor_mib: Option<u64>,
    pub(crate) persona: Option<String>,
    description: Option<String>,
}

/// Effective role in the versioned list output and the basis of resume drift.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Role {
    pub preset: Option<String>,
    pub model: Option<String>,
    pub harness: Option<String>,
    pub effort: Option<String>,
    pub perms: Option<Perms>,
    pub route: Option<String>,
    pub timeout_secs: Option<u64>,
    pub first_event_timeout_secs: Option<u64>,
    pub idle_timeout_secs: Option<u64>,
    pub require_billing: Option<Billing>,
    pub context_ceiling: u64,
    pub reserve_tokens: u64,
    pub on_ceiling: OnCeiling,
    pub memory_floor_mib: Option<u64>,
    pub persona: Option<String>,
    pub description: Option<String>,
    pub ceiling_source: String,
}

// The owner file has other consumers. Deserialize only rhand's three contract keys.
#[derive(Deserialize)]
struct OwnerPolicy {
    version: u64,
    roles: BTreeMap<String, u64>,
    reserve_tokens: u64,
}

impl OwnerPolicy {
    fn read(path: &Path) -> Result<Self, RhandError> {
        let data = std::fs::read(path).map_err(|e| policy_error(path, e))?;
        let policy: Self = serde_json::from_slice(&data).map_err(|e| policy_error(path, e))?;
        if policy.version != 1 {
            return Err(policy_error(
                path,
                format!("unsupported version {}; expected version 1", policy.version),
            ));
        }
        Ok(policy)
    }
}

fn policy_error(path: &Path, problem: impl std::fmt::Display) -> RhandError {
    cfg_err(format!(
        "role ceilings file '{}': {problem}. New role names must be added by the file's owner under roles in that JSON file.",
        path.display()
    ))
}

fn validate_ceiling(ceiling: u64, reserve: u64) -> Result<(), &'static str> {
    if ceiling == 0 {
        return Err("context_ceiling must be positive");
    }
    if reserve >= ceiling {
        return Err("reserve_tokens must be less than context_ceiling");
    }
    Ok(())
}

impl Config {
    pub(crate) fn validate_role_fields(&self) -> Result<(), RhandError> {
        if let Some(path) = &self.role_ceilings_file {
            if !path.is_absolute() {
                return Err(cfg_err("role_ceilings_file must be an absolute path"));
            }
        }
        for (name, role) in &self.roles {
            let error = |reason| cfg_err(format!("[roles.{name}]: {reason}"));
            if role.preset.is_none()
                && role
                    .model
                    .as_deref()
                    .is_none_or(|model| model.trim().is_empty())
            {
                return Err(error(
                    "set model (for example model = 'gpt-6-luna') or name an existing preset",
                ));
            }
            if self.role_ceilings_file.is_some() {
                if role.context_ceiling.is_some() || role.reserve_tokens.is_some() {
                    return Err(error(
                        "remove context_ceiling and reserve_tokens when role_ceilings_file supplies them",
                    ));
                }
            } else {
                let ceiling = role.context_ceiling.ok_or_else(|| {
                    error("context_ceiling is required without role_ceilings_file")
                })?;
                validate_ceiling(ceiling, role.reserve_tokens.unwrap_or(DEFAULT_RESERVE))
                    .map_err(error)?;
            }
        }
        Ok(())
    }

    pub(crate) fn validate_role_presets(&self) -> Result<(), RhandError> {
        for (name, role) in &self.roles {
            self.require_role_preset(name, role)?;
        }
        Ok(())
    }

    fn require_role_preset(&self, name: &str, role: &RoleSpec) -> Result<(), RhandError> {
        if let Some(preset) = &role.preset {
            if !self.presets.contains_key(preset) {
                return Err(cfg_err(format!(
                    "[roles.{name}] names unknown preset '{preset}'. Choose an existing preset ({}) or define [presets.{preset}].",
                    list_or_none(self.presets.keys()),
                )));
            }
        }
        Ok(())
    }

    /// Look up the loaded declaration without opening the advisory ceiling policy.
    pub fn role_spec(&self, name: &str) -> Result<&RoleSpec, RhandError> {
        self.roles.get(name).ok_or_else(|| {
            cfg_err(format!(
                "unknown role '{name}'. Available: {}. Define roles under [roles.<name>] in your user config.",
                list_or_none(self.roles.keys())
            ))
        })
    }

    pub fn role(&self, name: &str) -> Result<Role, RhandError> {
        let spec = self.role_spec(name)?;
        let owner = self.read_role_policy()?;
        self.effective_role(name, spec, owner.as_ref())
    }

    pub fn list_roles(&self) -> Result<BTreeMap<String, Role>, RhandError> {
        if self.roles.is_empty() {
            return Ok(BTreeMap::new());
        }
        let owner = self.read_role_policy()?;
        self.roles
            .iter()
            .map(|(name, spec)| {
                self.effective_role(name, spec, owner.as_ref())
                    .map(|role| (name.clone(), role))
            })
            .collect()
    }

    fn read_role_policy(&self) -> Result<Option<OwnerPolicy>, RhandError> {
        self.role_ceilings_file
            .as_deref()
            .map(OwnerPolicy::read)
            .transpose()
    }

    fn effective_role(
        &self,
        name: &str,
        spec: &RoleSpec,
        owner: Option<&OwnerPolicy>,
    ) -> Result<Role, RhandError> {
        self.require_role_preset(name, spec)?;
        let (context_ceiling, reserve_tokens, ceiling_source) =
            if let (Some(policy), Some(path)) = (owner, &self.role_ceilings_file) {
                let ceiling = *policy
                    .roles
                    .get(name)
                    .ok_or_else(|| policy_error(path, format!("no entry for role '{name}'")))?;
                validate_ceiling(ceiling, policy.reserve_tokens)
                    .map_err(|reason| policy_error(path, format!("role '{name}': {reason}")))?;
                (ceiling, policy.reserve_tokens, path.display().to_string())
            } else {
                let ceiling = spec.context_ceiling.ok_or_else(|| {
                    cfg_err(format!("[roles.{name}]: context_ceiling is required"))
                })?;
                let reserve = spec.reserve_tokens.unwrap_or(DEFAULT_RESERVE);
                validate_ceiling(ceiling, reserve)
                    .map_err(|reason| cfg_err(format!("[roles.{name}]: {reason}")))?;
                (ceiling, reserve, "user_config".into())
            };
        Ok(Role {
            preset: spec.preset.clone(),
            model: spec.model.clone(),
            harness: spec.harness.clone(),
            effort: spec.effort.clone(),
            perms: spec.perms,
            route: spec.route.clone(),
            timeout_secs: spec.timeout_secs,
            first_event_timeout_secs: spec.first_event_timeout_secs,
            idle_timeout_secs: spec.idle_timeout_secs,
            require_billing: spec.require_billing,
            context_ceiling,
            reserve_tokens,
            on_ceiling: spec.on_ceiling,
            memory_floor_mib: spec.memory_floor_mib,
            persona: spec.persona.clone(),
            description: spec.description.clone(),
            ceiling_source,
        })
    }
}

/// An explicit tag can confirm a selected role, but cannot override it.
pub fn set_role_tag(tags: &mut BTreeMap<String, String>, role: &str) -> Result<(), RhandError> {
    if let Some(value) = tags.get("role").filter(|value| value.as_str() != role) {
        return Err(cfg_err(format!(
            "tag role={value} conflicts with selected role '{role}'; use role={role} or remove the tag"
        )));
    }
    tags.insert("role".into(), role.into());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROLE: &str = "[roles.lead]\npreset = 'p'\n";
    const PRESET: &str = "\n[presets.p]\n";

    #[test]
    fn builtins_are_neutral_and_inline_fields_have_exact_defaults() {
        assert!(Config::builtin().roles.is_empty());
        assert!(Config::builtin().role_ceilings_file.is_none());
        for on_ceiling in ["", "on_ceiling = 'advise'\n"] {
            let config = Config::from_toml_str(&format!(
                "{ROLE}context_ceiling = 60000\n{on_ceiling}memory_floor_mib = 4096\npersona = 'lead'\ndescription = 'Leadership'\n{PRESET}"
            )).unwrap();
            let role = config.role("lead").unwrap();
            assert_eq!(role.preset.as_deref(), Some("p"));
            assert_eq!(role.context_ceiling, 60_000);
            assert_eq!(role.reserve_tokens, 50_000);
            assert_eq!(role.on_ceiling, OnCeiling::Advise);
            assert_eq!(role.memory_floor_mib, Some(4096));
            assert_eq!(role.persona.as_deref(), Some("lead"));
            assert_eq!(role.description.as_deref(), Some("Leadership"));
        }
        let config = Config::from_toml_str(&format!(
            "{ROLE}context_ceiling = 1\nreserve_tokens = 0\n{PRESET}"
        ))
        .unwrap();
        assert_eq!(config.role("lead").unwrap().reserve_tokens, 0);
    }

    #[test]
    fn invalid_inline_fields_are_config_errors() {
        for (toml, expected) in [
            ("[roles.lead]\ncontext_ceiling = 60000", "set model"),
            (ROLE, "context_ceiling is required"),
            (&format!("{ROLE}context_ceiling = 0"), "must be positive"),
            (&format!("{ROLE}context_ceiling = -10"), "invalid"),
            (&format!("{ROLE}context_ceiling = 10.5"), "invalid"),
            (
                &format!("{ROLE}context_ceiling = 50000"),
                "reserve_tokens must be less",
            ),
            (
                &format!("{ROLE}context_ceiling = 60000\nreserve_tokens = 60001"),
                "reserve_tokens must be less",
            ),
            (
                &format!("{ROLE}context_ceiling = 60000\nreserve_tokens = '50000'"),
                "invalid",
            ),
            (
                &format!("{ROLE}context_ceiling = 60000\nextra = 'typo'"),
                "unknown field",
            ),
            (
                &format!("{ROLE}context_ceiling = 60000\nextra_args = ['--flag']"),
                "unknown field",
            ),
            (
                &format!("{ROLE}context_ceiling = 60000\ndisable_sandbox = true"),
                "unknown field",
            ),
            (
                &format!("{ROLE}context_ceiling = 60000\non_ceiling = 'unknown'"),
                "unknown variant",
            ),
            (
                &format!("{ROLE}context_ceiling = 60000\nmemory_floor_mib = -1"),
                "invalid",
            ),
            (
                &format!("{ROLE}context_ceiling = 60000\npersona = 5"),
                "invalid",
            ),
            (
                &format!("{ROLE}context_ceiling = 60000\ndescription = false"),
                "invalid",
            ),
            ("role_ceilings_file = 'relative.json'", "absolute path"),
            (
                &format!(
                    "role_ceilings_file = '/owner/policy.json'\n{ROLE}context_ceiling = 60000"
                ),
                "remove context_ceiling and reserve_tokens",
            ),
            (
                &format!("role_ceilings_file = '/owner/policy.json'\n{ROLE}reserve_tokens = 0"),
                "remove context_ceiling and reserve_tokens",
            ),
        ] {
            let err = Config::from_toml_str(toml).unwrap_err();
            assert!(matches!(err, RhandError::Config(_)));
            assert!(err.to_string().contains(expected), "{err}");
        }
        for policy in ["roll", "stop"] {
            let err = Config::from_toml_str(&format!(
                "{ROLE}context_ceiling = 60000\non_ceiling = '{policy}'"
            ))
            .unwrap_err();
            assert!(
                err.to_string().contains("on_ceiling supports only advise"),
                "{err}"
            );
        }
    }

    #[test]
    fn role_preset_must_exist_and_projects_cannot_declare_policy_at_any_trust() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("config.toml");
        let project = dir.path().join(".rhand.toml");
        let inline = format!("{ROLE}context_ceiling = 60000");
        std::fs::write(&user, &inline).unwrap();
        let err = Config::load_from(Some((user, true)), project.clone(), false, None).unwrap_err();
        assert!(
            err.to_string()
                .contains("[roles.lead] names unknown preset 'p'"),
            "{err}"
        );
        for trust in ["1", "full"] {
            for contents in [&inline, "role_ceilings_file = '/owner/policy.json'"] {
                std::fs::write(&project, contents).unwrap();
                let err = Config::load_from(None, project.clone(), false, Some(trust)).unwrap_err();
                assert!(
                    err.to_string()
                        .contains("user-only at every project trust level"),
                    "{err}"
                );
            }
        }
    }

    #[test]
    fn owner_file_is_lazy_versioned_and_strict_about_authoritative_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.json");
        let config = Config::from_toml_str(&format!(
            "role_ceilings_file = '{}'\n{ROLE}{PRESET}",
            path.display()
        ))
        .unwrap();
        let check = |needle| {
            let err = config.role("lead").unwrap_err();
            assert!(matches!(err, RhandError::Config(_)), "{err}");
            let message = err.to_string();
            assert!(message.contains(path.to_str().unwrap()), "{message}");
            assert!(message.contains("added by the file's owner"), "{message}");
            assert!(message.contains(needle), "{message}");
        };
        check("role ceilings file");
        let unreadable = Config::from_toml_str(&format!(
            "role_ceilings_file = '{}'\n{ROLE}{PRESET}",
            dir.path().display()
        ))
        .unwrap()
        .role("lead")
        .unwrap_err();
        assert!(matches!(unreadable, RhandError::Config(_)));
        assert!(unreadable.to_string().contains("added by the file's owner"));
        for (content, expected) in [
            ("{", "EOF"),
            (
                r#"{"version":2,"roles":{"lead":60000},"reserve_tokens":1}"#,
                "expected version 1",
            ),
            (
                r#"{"version":"1","roles":{"lead":60000},"reserve_tokens":1}"#,
                "invalid type",
            ),
            (
                r#"{"version":1,"roles":{"other":60000},"reserve_tokens":1}"#,
                "no entry for role 'lead'",
            ),
            (
                r#"{"version":1,"roles":{"lead":10.5},"reserve_tokens":1}"#,
                "invalid type",
            ),
            (
                r#"{"version":1,"roles":{"lead":0},"reserve_tokens":0}"#,
                "must be positive",
            ),
            (
                r#"{"version":1,"roles":{"lead":60000},"reserve_tokens":60000}"#,
                "must be less",
            ),
            (
                r#"{"version":1,"roles":{"lead":60000},"reserve_tokens":"1"}"#,
                "invalid type",
            ),
            (r#"{"version":1,"roles":{"lead":60000}}"#, "missing field"),
        ] {
            std::fs::write(&path, content).unwrap();
            check(expected);
        }
        std::fs::write(&path, r#"{"version":1,"roles":{"lead":60000},"reserve_tokens":1,"enrollments":{"extra":true}}"#).unwrap();
        assert_eq!(config.role("lead").unwrap().context_ceiling, 60_000);
    }
}
