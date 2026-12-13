//! Installed Claude Code against a synthetic Anthropic endpoint in a private network namespace.

#[cfg(target_os = "linux")]
#[test]
fn installed_claude_read_only_limits_offered_tools() {
    use std::io::Write;
    use std::process::Command;

    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/common/claude_read_only.py"
    );
    let status = match Command::new("python3")
        .args([script, env!("CARGO_BIN_EXE_rhand")])
        .status()
    {
        Ok(status) => status,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            writeln!(
                std::io::stderr(),
                "SKIP offline Claude tool check: Python 3 is missing"
            )
            .expect("write offline Claude skip message");
            return;
        }
        Err(e) => panic!("start offline Claude tool check: {e}"),
    };
    assert!(status.success(), "offline Claude tool check: {status}");
}
