//! Exit codes and the CLI error type. Every error carries the exit code it maps to.

use rhand_core::{RhandError, Status};
use std::fmt;

pub const SUCCEEDED: i32 = 0;
pub const FAILED: i32 = 1;
pub const USAGE: i32 = 2;
pub const WAIT_TIMED_OUT: i32 = 75;
/// `wait --mail` returned because a listed run has unread mail for its caller (nothing settled).
pub const MAIL: i32 = 76;
pub const TIMED_OUT: i32 = 124;
pub const CANCELLED: i32 = 130;

pub fn for_status(s: Status) -> i32 {
    match s {
        Status::Succeeded => SUCCEEDED,
        Status::Failed => FAILED,
        Status::TimedOut => TIMED_OUT,
        Status::Cancelled => CANCELLED,
    }
}

/// An error the CLI prints as `rhand: <message>` and exits with `code`.
#[derive(Debug)]
pub struct CliError {
    pub code: i32,
    pub message: String,
}

impl CliError {
    pub fn usage(message: impl Into<String>) -> Self {
        CliError {
            code: USAGE,
            message: message.into(),
        }
    }
    pub fn failed(message: impl Into<String>) -> Self {
        CliError {
            code: FAILED,
            message: message.into(),
        }
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// The text of a caught panic payload (`&str` or `String`), else a placeholder.
pub fn panic_message(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "non-text panic payload".to_string())
}

/// Run adapter code; a panic becomes exit 1 naming the harness (never Rust's exit 101).
pub fn guard<T>(harness: &str, what: &str, f: impl FnOnce() -> CliResult<T>) -> CliResult<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|p| {
        Err(CliError::failed(format!(
            "harness '{harness}' adapter panicked during {what}: {}. This is a bug in that adapter; \
             other harnesses are unaffected (use -H to pick one).",
            panic_message(&*p)
        )))
    })
}

/// Config, unsupported asks, unknown ids and parse problems are the caller's to
/// fix (exit 2); I/O and anything else is an operational failure (exit 1).
impl From<RhandError> for CliError {
    fn from(e: RhandError) -> Self {
        let code = match &e {
            RhandError::Config(_)
            | RhandError::Unsupported(_)
            | RhandError::NotFound(_)
            | RhandError::Parse(_)
            | RhandError::HarnessNotFound { .. } => USAGE,
            RhandError::Admission(_) => FAILED,
            RhandError::Io(_) | RhandError::Json(_) | RhandError::Other(_) => FAILED,
        };
        CliError {
            code,
            message: teach(&e.to_string()),
        }
    }
}

/// Where a declared harness lives, said in terms an installed binary can act on.
///
/// Hosted mode (`RHAND_HOST`, ARCHITECTURE §3b) has no personal config: the only user layer is
/// the host file's `config`, so that is what an agent is told to edit. In personal mode,
/// `RHAND_NO_USER_CONFIG=1` makes every user config file unread (an explicit `RHAND_CONFIG`
/// too), which the text says so a file that exists is not blamed.
pub fn declare_hint() -> String {
    const TEMPLATE: &str = "(print a complete commented template: rhand list harnesses --template)";
    if let Some(snap) = rhand_runtime::host::active() {
        return match &snap.config {
            Some(cfg) => format!(
                "Declare custom harnesses as [harnesses.<id>] in {}, this environment's \
config file (the host file's `config` key) {TEMPLATE}",
                cfg.display()
            ),
            None => format!(
                "Declare custom harnesses as [harnesses.<id>] in a config file, but the host file {} \
sets no `config`: add `config = \"/abs/path/config.toml\"` to it and declare them there {TEMPLATE}",
                snap.path.display()
            ),
        };
    }
    let mut hint = format!(
        "Declare custom harnesses as [harnesses.<id>] in $RHAND_CONFIG or ~/.config/rhand/config.toml {TEMPLATE}"
    );
    if rhand_config::no_user_config() {
        hint.push_str(
            ". RHAND_NO_USER_CONFIG=1 is set, so no user config file (including $RHAND_CONFIG) is read; unset it to use one",
        );
    }
    hint
}

/// Rewrite library error text that points at repo-relative docs or an unnamed "config"
/// into something an installed binary can act on.
pub fn teach(msg: &str) -> String {
    msg.replace(
        "Declare custom harnesses under [harnesses.<id>] in config.",
        &format!("{}.", declare_hint()),
    )
    .replace(
        "(see docs/adapters/generic.md)",
        "(every accepted field: rhand list harnesses --template)",
    )
}

/// Message marker for a closed stdout (`rhand ... | head`): main exits quietly.
pub const BROKEN_PIPE: &str = "io: broken pipe";
/// 128 + SIGPIPE, what a shell reports for a tool killed by a closed pipe.
pub const BROKEN_PIPE_CODE: i32 = 141;

/// Mailbox refusals are the caller's to fix (exit 2) with the journal's code in the text, so
/// an agent can branch on `mailbox_closed:` and friends; only I/O is an operational failure.
impl From<rhand_runtime::mailbox::MailError> for CliError {
    fn from(e: rhand_runtime::mailbox::MailError) -> Self {
        use rhand_runtime::mailbox::MailCode;
        CliError {
            code: if e.code == MailCode::Io {
                FAILED
            } else {
                USAGE
            },
            message: teach(&e.to_string()),
        }
    }
}

impl From<std::io::Error> for CliError {
    fn from(e: std::io::Error) -> Self {
        if e.kind() == std::io::ErrorKind::BrokenPipe {
            return CliError::failed(BROKEN_PIPE);
        }
        CliError::failed(format!("io: {e}"))
    }
}

impl From<serde_json::Error> for CliError {
    fn from(e: serde_json::Error) -> Self {
        CliError::failed(format!("json: {e}"))
    }
}

pub type CliResult<T = i32> = Result<T, CliError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_turns_adapter_panic_into_exit_1_naming_the_harness() {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let r: CliResult<()> = guard("codex", "sessions list", || panic!("not yet implemented"));
        std::panic::set_hook(prev);
        let e = r.unwrap_err();
        assert_eq!(e.code, FAILED);
        assert!(
            e.message.contains("'codex'") && e.message.contains("not yet implemented"),
            "{e}"
        );
        assert_eq!(guard("x", "y", || Ok(7)).unwrap(), 7);
    }

    #[test]
    fn status_codes_match_contract() {
        assert_eq!(for_status(Status::Succeeded), 0);
        assert_eq!(for_status(Status::Failed), 1);
        assert_eq!(for_status(Status::TimedOut), 124);
        assert_eq!(for_status(Status::Cancelled), 130);
    }

    #[test]
    fn teach_replaces_repo_paths_and_names_the_config_file() {
        let m = teach("unknown harness 'x'. Available: a. Declare custom harnesses under [harnesses.<id>] in config.");
        assert!(
            m.contains("~/.config/rhand/config.toml")
                && m.contains("rhand list harnesses --template"),
            "{m}"
        );
        let m = teach("[harnesses.x]: missing field `bin` (see docs/adapters/generic.md)");
        assert!(!m.contains("docs/") && m.contains("--template"), "{m}");
    }

    #[test]
    fn broken_pipe_is_marked() {
        let e = CliError::from(std::io::Error::from(std::io::ErrorKind::BrokenPipe));
        assert_eq!(e.message, BROKEN_PIPE);
    }

    #[test]
    fn config_errors_are_usage_io_is_failure() {
        assert_eq!(CliError::from(RhandError::Config("x".into())).code, 2);
        assert_eq!(CliError::from(RhandError::Unsupported("x".into())).code, 2);
        assert_eq!(CliError::from(RhandError::NotFound("x".into())).code, 2);
        assert_eq!(CliError::from(RhandError::Other("x".into())).code, 1);
    }
}
