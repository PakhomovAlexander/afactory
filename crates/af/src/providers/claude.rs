//! Claude's token-free CLI login-status protocol.

use super::login_probe::{CommandLogin, LoginProbe};
use super::*;

const LOGIN_STATUS: CommandLogin = CommandLogin {
    args: &["auth", "status", "--json"],
    timeout: CLAUDE_STRUCTURAL_TIMEOUT,
    status_on_stderr: false,
    recognizes: status_answered,
    parse: parse_claude_status,
};

pub(super) fn probe_login(probe: &LoginProbe<'_>) -> Result<LoginAnswer, AuthenticationProbe> {
    probe.command(&LOGIN_STATUS)
}

/// Task identity checks use their original Attempt deadline.
pub(super) fn probe_status_before(
    program: &Path,
    spec: &ProviderSpec,
    probe_path: &std::ffi::OsStr,
    cancelled: &AtomicBool,
    attempt_deadline: Option<Instant>,
) -> Result<ProbeOutput, String> {
    run_probe_capped(
        &LOGIN_STATUS,
        program,
        spec,
        probe_path,
        cancelled,
        attempt_deadline,
        None,
    )
}

pub(super) fn status_answered(captured: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(captured).is_ok()
}

pub(super) fn parse_claude_status(success: bool, stdout: &str) -> (String, String, String) {
    let parsed: serde_json::Value = match serde_json::from_str(stdout) {
        Ok(value) => value,
        Err(error) => {
            if !success {
                return (
                    "unavailable".to_string(),
                    "-".to_string(),
                    "Claude auth status exited unsuccessfully".to_string(),
                );
            }
            return (
                "unknown".to_string(),
                "-".to_string(),
                format!("unrecognized Claude auth status shape: {error}"),
            );
        }
    };
    match parsed.get("loggedIn").and_then(serde_json::Value::as_bool) {
        Some(true) if !success => {
            return (
                "unavailable".to_string(),
                "-".to_string(),
                "Claude auth status exited unsuccessfully".to_string(),
            );
        }
        Some(true) => {}
        Some(false) => {
            return (
                "not authenticated".to_string(),
                "-".to_string(),
                String::new(),
            );
        }
        None => {
            return (
                "unknown".to_string(),
                "-".to_string(),
                "unrecognized Claude auth status shape: `loggedIn` is not boolean".to_string(),
            );
        }
    }
    let method = normalize_claude_method(
        parsed
            .get("authMethod")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown"),
    );
    let provider = normalize_claude_provider(
        parsed
            .get("apiProvider")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown"),
    );
    (
        "authenticated".to_string(),
        format!("{method} / {provider}"),
        String::new(),
    )
}

fn normalize_claude_method(value: &str) -> &'static str {
    match value {
        "api_key" => "api_key",
        "claude.ai" => "claude.ai",
        "oauth" => "oauth",
        _ => "other",
    }
}

fn normalize_claude_provider(value: &str) -> &'static str {
    match value {
        "firstParty" => "firstParty",
        "bedrock" => "bedrock",
        "vertex" => "vertex",
        _ => "other",
    }
}
