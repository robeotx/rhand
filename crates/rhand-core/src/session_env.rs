//! Inherited session markers shared by every harness launch.

/// Claude Code parent-session markers (verified against Claude Code 2.1.308).
pub const CLAUDE: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_ACTION",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_PID",
    "CLAUDE_EFFORT",
    "CLAUDE_AGENT_SDK_VERSION",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_SESSION_KIND",
    "CLAUDE_CODE_SESSION_NAME",
    "CLAUDE_CODE_SESSION_LOG",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_RESUME_FROM_SESSION",
    "CLAUDE_CODE_BRIDGE_SESSION_ID",
    "CLAUDE_CODE_REMOTE_SESSION_ID",
    "CLAUDE_CODE_HOST_SESSION_ID",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_AGENT",
    "CLAUDE_CODE_SUBSCRIPTION_TYPE",
    "CLAUDE_CODE_RATE_LIMIT_TIER",
    "AI_AGENT",
    "TRACEPARENT",
];

/// Codex tool-session markers (verified against Codex CLI 0.163.0).
pub const CODEX: &[&str] = &["CODEX_THREAD_ID", "CODEX_SESSION_ID", "CODEX_TOOL_CALL_ID"];

const MUSE: &[&str] = &["MUSE_SESSION_ID", "MUSE_THREAD_ID"];

/// Names to remove from a child before applying explicit environment overlays.
pub fn unset() -> Vec<String> {
    [CLAUDE, CODEX, MUSE]
        .into_iter()
        .flatten()
        .map(|&name| name.to_owned())
        .collect()
}
