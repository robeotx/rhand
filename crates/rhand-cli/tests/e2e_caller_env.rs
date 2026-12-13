//! Real CLI and a declared shell expose the effective child environment.

mod common;

use common::{parse_result, TestEnv};
use std::os::unix::fs::PermissionsExt;

fn declared_shell_output(route: &[&str]) -> String {
    let mut env = TestEnv::new();
    env.with_config(
        r#"
[harnesses.session-probe]
bin = "/bin/sh"
args = ["-c", '''printf '%s/%s/%s\n' "${CLAUDE_CODE_SESSION_ID-unset}" "${CODEX_THREAD_ID-unset}" "${MUSE_SESSION_ID-unset}"''']
success = "exit_code"

[routes.session-overlay]
harness = "session-probe"
billing = "unknown"
env = { CODEX_THREAD_ID = "explicit-codex-thread" }
"#,
    );
    let output = env
        .rhand_bare()
        .env("CLAUDE_CODE_SESSION_ID", "ancestor-claude")
        .env("CODEX_THREAD_ID", "ancestor-codex")
        .env("MUSE_SESSION_ID", "ancestor-muse")
        .args(["run", "-H", "session-probe", "--json"])
        .args(route)
        .arg("probe")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    parse_result(&output.stdout)
        .final_text
        .expect("shell output")
        .trim()
        .to_string()
}

#[test]
fn declared_child_drops_inherited_caller_sessions() {
    assert_eq!(declared_shell_output(&[]), "unset/unset/unset");
}

#[test]
fn declared_child_keeps_route_caller_session_override() {
    assert_eq!(
        declared_shell_output(&["--route", "session-overlay"]),
        "unset/explicit-codex-thread/unset"
    );
}

#[test]
fn r53_personal_git_credentials_are_noninteractive() {
    let mut env = TestEnv::new();
    env.with_config(
        r#"
[harnesses.git-probe]
bin = "/bin/sh"
args = ["-c", '''
printf '%s/%s/%s\n' "${SSH_ASKPASS-unset}" "${GIT_ASKPASS-unset}" "${GIT_TERMINAL_PROMPT-unset}"
printf 'protocol=https\nhost=r53.invalid\n\n' |
    git -c credential.helper= credential fill 2>git.stderr
printf 'git exit=%s\n' "$?"
''']
success = "exit_code"
"#,
    );
    let recorder = env.write("record-askpass", "#!/bin/sh\ntouch askpass-ran\nexit 1\n");
    std::fs::set_permissions(&recorder, std::fs::Permissions::from_mode(0o700)).unwrap();
    for explicit in [true, false] {
        let mut cmd = env.rhand_bare();
        cmd.env("LC_ALL", "C")
            .env("SSH_ASKPASS", &recorder)
            .env("GIT_ASKPASS", &recorder)
            .env("GIT_TERMINAL_PROMPT", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_COUNT", "0")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .args(["run", "-H", "git-probe", "--json"]);
        if explicit {
            cmd.arg("--env")
                .arg(format!("GIT_ASKPASS={}", recorder.display()));
        }
        let output = cmd.arg("probe").output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let result = parse_result(&output.stdout);
        let marker = env.work.join("askpass-ran");
        let text = result.final_text.unwrap();
        if explicit {
            assert!(
                text.contains(&format!("/{}/", recorder.display())),
                "{text}"
            );
            assert!(marker.is_file(), "Git should invoke the explicit recorder");
            std::fs::remove_file(marker).unwrap();
        } else {
            assert!(!marker.exists(), "Git invoked inherited askpass");
            assert_eq!(text.trim(), "unset/unset/0\ngit exit=128");
            let git_stderr = std::fs::read_to_string(env.work.join("git.stderr")).unwrap();
            assert!(
                git_stderr.contains("terminal prompts disabled"),
                "{git_stderr}"
            );
            for name in ["SSH_ASKPASS", "GIT_ASKPASS"] {
                assert!(result
                    .route
                    .env_unset_applied
                    .iter()
                    .any(|unset| unset == name));
            }
        }
    }
}
