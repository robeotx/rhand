//! Shared compact launch acknowledgment for CLI stderr and MCP responses.
use rhand_config::Overrides;
use rhand_core::RunRequest;

/// Keep caller-controlled values within one whitespace-free terminal field.
pub fn atom(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() || c.is_whitespace() {
                '_'
            } else {
                c
            }
        })
        .collect()
}

pub fn launch_ack(id: &str, req: &RunRequest, ov: &Overrides, warnings: &[String]) -> String {
    let mut ack = format!(
        "rhand: run_id={id} {}/{} e={} perms={} t={}",
        atom(&req.harness),
        atom(req.model.as_deref().unwrap_or("-")),
        atom(req.effort.as_deref().unwrap_or("-")),
        serde_json::to_value(req.perms)
            .expect("permission value")
            .as_str()
            .expect("permission name"),
        req.timeout_secs
            .map_or_else(|| "none".into(), |v| format!("{v}s")),
    );
    let mut defaults = Vec::new();
    for (key, label, explicit) in [
        ("harness", "harness", ov.harness.is_some()),
        ("model", "model", ov.model.is_some()),
        ("effort", "effort", ov.effort.is_some()),
        ("perms", "perms", ov.perms.is_some()),
        (
            "timeout_secs",
            "t",
            ov.timeout_secs.is_some() || ov.no_timeout,
        ),
    ] {
        if explicit {
            continue;
        }
        let source = req
            .provenance
            .get(key)
            .map(String::as_str)
            .unwrap_or("native");
        let source = if source.starts_with("run:") {
            format!("run:{}", source.split(':').nth(1).unwrap_or("unknown"))
        } else {
            match source.split(':').next().unwrap_or("native") {
                "model-alias" | "inferred" if key == "harness" => "-m",
                "model-alias" => "alias",
                other => other,
            }
            .to_string()
        };
        defaults.push(format!("{label}({})", atom(&source)));
    }
    if !defaults.is_empty() {
        ack.push_str(&format!(" | dflt: {}", defaults.join(",")));
    }
    if !warnings.is_empty() {
        // Leave the short acknowledgment budget for actionable launch warnings.
        let compact: Vec<_> = warnings
            .iter()
            .filter(|w| *w != crate::admission::MCP_CHECK_NOTE)
            .map(|w| {
                if w.starts_with("effort on haiku is unverified") {
                    "haiku effort unverified".to_string()
                } else {
                    w.chars()
                        .filter(|c| !c.is_control() || c.is_whitespace())
                        .collect()
                }
            })
            .collect();
        let words: Vec<_> = compact.iter().flat_map(|w| w.split_whitespace()).collect();
        let warning = if words.len() > 8 {
            format!("{} …", words[..7].join(" "))
        } else {
            words.join(" ")
        };
        if !warning.is_empty() {
            ack.push_str(&format!(" | warn: {warning}"));
        }
    }
    ack.push_str(&format!(" | stop: rhand cancel {id}"));
    ack
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhand_core::Perms;

    #[test]
    fn explicit_fields_omit_defaults_and_warnings_stay_compact() {
        let req = RunRequest {
            harness: "codex".into(),
            model: Some("gpt-6.1-sol".into()),
            effort: Some("high".into()),
            perms: Perms::Yolo,
            timeout_secs: None,
            ..Default::default()
        };
        let ov = Overrides {
            harness: Some(req.harness.clone()),
            model: req.model.clone(),
            effort: req.effort.clone(),
            perms: Some(req.perms),
            no_timeout: true,
            ..Default::default()
        };
        assert_eq!(
            launch_ack("ID", &req, &ov, &[]),
            "rhand: run_id=ID codex/gpt-6.1-sol e=high perms=yolo t=none | stop: rhand cancel ID"
        );
        let ack = launch_ack(
            "ID",
            &req,
            &ov,
            &["effort on haiku is unverified for claude 2.1.308".into()],
        );
        assert!(ack.contains("| warn: haiku effort unverified | stop:"));
    }

    #[test]
    fn default_sources_and_single_line_are_preserved() {
        let req = RunRequest {
            harness: "agy".into(),
            model: Some("gemini-4-argon-medium".into()),
            effort: Some("medium".into()),
            timeout_secs: Some(3600),
            provenance: [
                ("harness".into(), "model-alias:argon".into()),
                ("effort".into(), "model-alias:argon".into()),
                ("perms".into(), "builtin".into()),
                ("timeout_secs".into(), "defaults".into()),
            ]
            .into(),
            ..Default::default()
        };
        let ov = Overrides {
            model: Some("argon".into()),
            ..Default::default()
        };
        let ack = launch_ack(
            "ID",
            &req,
            &ov,
            &["one\ntwo three four five six seven eight nine ten".into()],
        );
        assert!(ack.contains("dflt: harness(-m),effort(alias),perms(builtin),t(defaults)"));
        assert_eq!(ack.lines().count(), 1);
        let warning = ack
            .split("| warn: ")
            .nth(1)
            .unwrap()
            .split(" | stop:")
            .next()
            .unwrap();
        assert!(warning.split_whitespace().count() <= 8);
    }

    #[test]
    fn caller_values_cannot_inject_terminal_controls() {
        let req = RunRequest {
            model: Some("native\n\u{1b}[2J".into()),
            ..Default::default()
        };
        let ack = launch_ack("ID", &req, &Overrides::default(), &["note\u{1b}[2J".into()]);
        assert!(!ack.chars().any(char::is_control));
    }

    #[test]
    fn retained_timeout_names_its_source_run() {
        let req = RunRequest {
            provenance: [("timeout_secs".into(), "run:SOURCE:cli".into())].into(),
            ..Default::default()
        };
        let ack = launch_ack("NEW", &req, &Overrides::default(), &[]);
        assert!(ack.contains("t(run:SOURCE)"), "{ack}");
    }
}
