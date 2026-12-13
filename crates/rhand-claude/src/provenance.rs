//! Session provenance stamp.
//!
//! Every claude session rhand starts carries one `--settings` JSON whose Stop hook command is a
//! no-op plus a trailing shell comment naming the transcript's OWN session id. Claude logs each
//! firing as a `system`/`stop_hook_summary` line carrying the command, once per completed turn,
//! so a session classifier can tell a rhand-driven transcript from the user's own (the prompts
//! rhand sends are otherwise ordinary `user` messages).
//!
//! Verified live on claude 2.1.317:
//! flag-settings Stop hooks are added to the user's own Stop hooks, survive
//! `--setting-sources=project`, and fire on `-p --resume`.

use rhand_core::{Failure, FailureClass, RhandError};
use serde_json::{json, Map, Value};

/// The Stop hook command. `{session}` is replaced by the transcript's session id. This exact
/// string is the classifier contract (format being confirmed with its owner): change it here only.
pub const STAMP_COMMAND: &str = "true # rhand-provenance v1 origin=rhand session={session}";

/// `native_code` of a refused caller flag that would break the stamp's self-reference.
pub const PROVENANCE_CONFLICT: &str = "provenance_conflict";

/// Caller flags that would break the stamp's self-reference, with the reason. `--setting-sources`
/// is not here: flag settings survive it (live, 2.1.317); hosted mode refuses it separately.
const REFUSED: &[(&str, &str)] = &[
    (
        "--settings",
        "a second --settings replaces rhand's (claude keeps only the last one)",
    ),
    (
        "--session-id",
        "rhand sets the session id itself so the stamp names the transcript's own id",
    ),
    (
        "--fork-session",
        "a fork writes a new session id the stamp cannot know before spawn",
    ),
    (
        "--resume",
        "use rhand's --resume, so the stamp names the resumed id",
    ),
    (
        "-r",
        "use rhand's --resume, so the stamp names the resumed id",
    ),
    (
        "--continue",
        "continuing the latest session picks an id rhand cannot know before spawn",
    ),
    (
        "-c",
        "continuing the latest session picks an id rhand cannot know before spawn",
    ),
    (
        "--from-pr",
        "resuming by PR picks an id rhand cannot know before spawn",
    ),
];

/// The command for `session_id`. The id lands in an EXECUTED shell command line, so only
/// `[0-9A-Za-z-]+` (full match) is accepted: anything else could end the comment.
pub fn stamp_command(session_id: &str) -> Result<String, RhandError> {
    let safe = !session_id.is_empty()
        && session_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if !safe {
        return Err(RhandError::Unsupported(format!(
            "claude session id {session_id:?} cannot be stamped: it is embedded in an executed \
             shell command, so only [0-9A-Za-z-] is accepted. Pass the session UUID exactly as \
             rhand reported it (native_session_id)"
        )));
    }
    Ok(STAMP_COMMAND.replace("{session}", session_id))
}

/// The `--settings` value carrying the stamp for `session_id`.
pub fn stamp_settings(session_id: &str) -> Result<Value, RhandError> {
    Ok(json!({
        "hooks": { "Stop": [ { "matcher": "*", "hooks": [
            { "type": "command", "command": stamp_command(session_id)? }
        ] } ] }
    }))
}

/// Merge the JSON object `extra` into the `--settings` value already in `args`, so claude sees
/// one `--settings` (a second would replace the first). A key on both sides is refused rather
/// than silently overwritten. Returns false when `args` has no `--settings <json>` pair.
pub fn merge_into_settings(args: &mut [String], extra: &str) -> Result<bool, RhandError> {
    let Some(i) = args.iter().position(|a| a == "--settings") else {
        return Ok(false);
    };
    let bad = |what: &str| {
        RhandError::Unsupported(format!(
            "Claude settings merge failed ({what}). Report this with a minimal redacted example."
        ))
    };
    let slot = args
        .get_mut(i + 1)
        .ok_or_else(|| bad("no value after --settings"))?;
    let mut base: Map<String, Value> = match serde_json::from_str(slot) {
        Ok(Value::Object(m)) => m,
        _ => return Err(bad("rhand's own --settings is not a JSON object")),
    };
    let Ok(Value::Object(add)) = serde_json::from_str::<Value>(extra) else {
        return Err(bad("the hosted --settings is not a JSON object"));
    };
    for (k, v) in add {
        if base.contains_key(&k) {
            return Err(bad(&format!("both sides set {k:?}")));
        }
        base.insert(k, v);
    }
    *slot = Value::Object(base).to_string();
    Ok(true)
}

/// Refuse caller `extra_args` that would break the stamp's self-reference (typed, before spawn).
pub fn refuse_conflicts(extra_args: &[String]) -> Result<(), Failure> {
    for a in extra_args {
        let hit = REFUSED.iter().find(|(flag, _)| {
            a == flag
                || a.strip_prefix(flag).is_some_and(|r| {
                    // `--flag=v`; a short `-r` also takes `-rVALUE`.
                    r.starts_with('=') || *flag == "-r"
                })
        });
        if let Some((flag, why)) = hit {
            let mut f = Failure::new(
                FailureClass::InvalidRequest,
                format!(
                    "claude extra_args pass {a}, which would break rhand's provenance stamp: {why}. \
                     rhand stamps every claude session with its own session id (Stop hook in one \
                     --settings); remove {flag} from the passthrough args{}",
                    if *flag == "--settings" {
                        ", and put those settings in your claude settings.json, which merges"
                    } else {
                        ""
                    }
                ),
                "adapter",
            );
            f.native_code = Some(PROVENANCE_CONFLICT.into());
            return Err(f);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamp_has_the_exact_contract_format() {
        let id = "3073442a-e09d-453a-b9e8-685fbdcfbf24";
        assert_eq!(
            stamp_command(id).unwrap(),
            format!("true # rhand-provenance v1 origin=rhand session={id}")
        );
    }

    #[test]
    fn id_gate_rejects_anything_outside_the_charset() {
        for bad in [
            "",
            "a b",
            "a\nb",
            "abc\n",
            "a;rm -rf x",
            "a$(x)",
            "ä",
            "a_b",
            "a/b",
        ] {
            assert!(
                matches!(stamp_command(bad), Err(RhandError::Unsupported(m)) if m.contains("[0-9A-Za-z-]")),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn merge_folds_into_the_single_settings_value() {
        let mut args = vec![
            "-p".to_string(),
            "--settings".into(),
            stamp_settings("abc").unwrap().to_string(),
        ];
        let ex = json!({"claudeMdExcludes": ["/h/CLAUDE.md"]}).to_string();
        assert!(merge_into_settings(&mut args, &ex).unwrap());
        assert_eq!(args.iter().filter(|a| *a == "--settings").count(), 1);
        let v: Value = serde_json::from_str(&args[2]).unwrap();
        assert_eq!(v["claudeMdExcludes"], json!(["/h/CLAUDE.md"]));
        assert_eq!(
            v["hooks"]["Stop"][0]["hooks"][0]["command"],
            "true # rhand-provenance v1 origin=rhand session=abc"
        );
        // A key on both sides is refused, never silently overwritten.
        let clash = json!({"hooks": {}}).to_string();
        assert!(merge_into_settings(&mut args, &clash).is_err());
        // No --settings in args: the caller falls back to a plain prepend.
        assert!(!merge_into_settings(&mut ["-p".to_string()], &ex).unwrap());
    }

    #[test]
    fn conflicting_extra_args_are_refused_typed() {
        for a in [
            "--settings",
            "--settings={}",
            "--session-id",
            "--session-id=x",
            "--fork-session",
            "--resume",
            "--resume=x",
            "-r",
            "-rabc",
            "--continue",
            "-c",
            "--from-pr",
            "--from-pr=7",
        ] {
            let f = refuse_conflicts(&[a.to_string()]).expect_err(a);
            assert_eq!(f.class, FailureClass::InvalidRequest, "{a}");
            assert_eq!(f.native_code.as_deref(), Some(PROVENANCE_CONFLICT), "{a}");
            assert!(f.message.contains("provenance stamp"), "{a}: {}", f.message);
        }
        // Allowed: flag settings survive --setting-sources (live 2.1.317), and look-alikes pass.
        let ok: Vec<String> = [
            "--setting-sources=project",
            "--add-dir",
            "/x",
            "--settingsx",
            "-cx",
        ]
        .map(String::from)
        .to_vec();
        assert!(refuse_conflicts(&ok).is_ok());
    }
}
