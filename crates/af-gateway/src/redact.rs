//! Credential and header redaction delegated strictly to `crates/af-redact`.

use std::collections::BTreeMap;

/// Placeholder replacing redacted header values or secret-bearing names.
pub const REDACTED_VALUE: &str = "[redacted]";

/// Headers that always carry authentication/session material in HTTP ingress.
const SENSITIVE_HEADERS: [&str; 6] = [
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
    "x-af-signature",
    "x-api-key",
];

/// Sanitize and redact a single diagnostic or error line via `af-redact`.
pub fn redact_line(line: &str) -> String {
    af_redact::bounded_cli_line(line)
}

/// Sanitize and redact arbitrary diagnostic bytes via `af-redact`.
///
/// If the raw payload carries auth or login-challenge markers anywhere in the stream,
/// the entire diagnostic capture is withheld.
pub fn redact_diagnostic_bytes(bytes: &[u8]) -> String {
    if af_redact::carries_auth_material(bytes) {
        return af_redact::WITHHELD_LINE.to_string();
    }
    let lossy = String::from_utf8_lossy(bytes);
    af_redact::bounded_cli_line(&lossy)
}

/// Return a redacted copy of HTTP headers safe for audit logs and diagnostics.
pub fn redact_headers(headers: &[(String, String)]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (name, value) in headers {
        let lower_name = name.to_ascii_lowercase();
        let safe_name = if af_redact::name_is_credential(&lower_name) {
            REDACTED_VALUE.to_string()
        } else {
            lower_name.clone()
        };
        let sensitive_name = SENSITIVE_HEADERS.contains(&lower_name.as_str())
            || af_redact::secret_name(&lower_name)
            || af_redact::name_is_credential(&lower_name);
        let safe_value = if sensitive_name
            || af_redact::looks_like_credential(value)
            || af_redact::carries_auth_material(value.as_bytes())
        {
            REDACTED_VALUE.to_string()
        } else {
            af_redact::bounded_cli_line(value)
        };
        out.insert(safe_name, safe_value);
    }
    out
}

/// Redact a token or path segment before logging if it looks like a credential.
pub fn redact_token(token: &str) -> String {
    if af_redact::looks_like_credential(token) || af_redact::carries_auth_material(token.as_bytes())
    {
        REDACTED_VALUE.to_string()
    } else {
        af_redact::bounded_cli_line(token)
    }
}
