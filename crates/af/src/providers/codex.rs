//! Codex's token-free CLI login-status protocol.

use super::login_probe::{CommandLogin, LoginProbe};
use super::*;

const LOGIN_STATUS: CommandLogin = CommandLogin {
    args: &["login", "status"],
    timeout: PROBE_TIMEOUT,
    // Codex deliberately renders login status on stderr.
    status_on_stderr: true,
    recognizes: status_answered,
    parse: parse_codex_status,
};

pub(super) fn probe_login(probe: &LoginProbe<'_>) -> Result<LoginAnswer, AuthenticationProbe> {
    probe.command(&LOGIN_STATUS)
}

pub(super) fn status_answered(captured: &str) -> bool {
    captured
        .lines()
        .any(|line| line.trim().starts_with("Logged in using "))
        || codex_reports_logged_out(captured)
}

/// Whether `codex login status` said it has no login: its whole answer is the CLI's logged-out
/// line, nothing more. A logged-out default context is left out of the listing once its kind is
/// registered (ADR-0141), so any other output, including an error that mentions "not logged in"
/// or prints that line beside a diagnostic, stays a failed probe, which is listed.
fn codex_reports_logged_out(captured: &str) -> bool {
    captured.trim().eq_ignore_ascii_case("not logged in")
}

pub(super) fn parse_codex_status(success: bool, stdout: &str) -> (String, String, String) {
    if let Some(auth_type) = stdout
        .lines()
        .find_map(|line| line.trim().strip_prefix("Logged in using "))
    {
        if !success {
            return (
                "unavailable".to_string(),
                "-".to_string(),
                "Codex login status exited unsuccessfully".to_string(),
            );
        }
        return (
            "authenticated".to_string(),
            normalize_codex_auth(auth_type).to_string(),
            String::new(),
        );
    }
    if codex_reports_logged_out(stdout) {
        return (
            "not authenticated".to_string(),
            "-".to_string(),
            String::new(),
        );
    }
    if !success {
        return (
            "unavailable".to_string(),
            "-".to_string(),
            "Codex login status exited unsuccessfully".to_string(),
        );
    }
    ("unknown".to_string(), "-".to_string(), String::new())
}

fn normalize_codex_auth(value: &str) -> &'static str {
    let normalized = value.trim().to_ascii_lowercase();
    if normalized == "chatgpt" {
        "ChatGPT"
    } else if normalized.contains("api key") {
        "API key"
    } else {
        "other"
    }
}
