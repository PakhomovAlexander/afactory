//! Shared credential detection and bounded diagnostic text redaction.
//!
//! Provider text passes through [`bounded_cli_line`] to strip terminal escapes and controls,
//! collapse whitespace, and judge the whole line before truncation. [`carries_auth_material`]
//! also detects credentials and login challenges that require withholding an entire capture.

/// What af prints in place of a Provider-authored line that looks like credential material.
pub const WITHHELD_LINE: &str = "[line withheld: looks like credential material]";

/// Name parts that make an assignment (`NAME=value`, `NAME: value`) or a JSON member name look
/// like a secret.
pub const SECRET_NAME_PARTS: [&str; 8] = [
    "key",
    "token",
    "secret",
    "password",
    "passwd",
    "passphrase",
    "credential",
    "auth",
];

/// Whole name segments, between `_`, `-`, `.` or the name's ends, that make a name look like a
/// secret although they are too short to be matched as parts (`--pw`, `DB_PW`).
const SECRET_NAME_SEGMENTS: [&str; 1] = ["pw"];

/// Name parts whose value may follow after whitespace alone (`password hunter2`,
/// `--password hunter2`, a `.netrc` line), not only after `=` or `:`.
const SPACED_SECRET_NAME_PARTS: [&str; 3] = ["password", "passwd", "passphrase"];

/// Words that follow a password name in prose (`password is incorrect`, `password for alice`)
/// rather than being its value.
const PROSE_AFTER_PASSWORD: [&str; 52] = [
    "a",
    "again",
    "an",
    "and",
    "are",
    "as",
    "at",
    "authentication",
    "be",
    "by",
    "can",
    "cannot",
    "change",
    "changed",
    "did",
    "do",
    "does",
    "expired",
    "failed",
    "field",
    "for",
    "from",
    "has",
    "have",
    "if",
    "in",
    "incorrect",
    "invalid",
    "is",
    "manager",
    "may",
    "must",
    "no",
    "not",
    "of",
    "on",
    "or",
    "please",
    "prompt",
    "required",
    "reset",
    "should",
    "the",
    "to",
    "too",
    "was",
    "when",
    "will",
    "with",
    "wrong",
    "you",
    "your",
];

/// Phrases that name the account a login holds (`Logged in as alice@example.com`): an account
/// identity is withheld like a credential.
const ACCOUNT_PHRASES: [&str; 3] = ["logged in as", "signed in as", "authenticated as"];

/// Prefixes Providers and forges give their tokens, matched at the start of a word.
const TOKEN_PREFIXES: [&str; 14] = [
    "sk-",
    "sk_",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxr-",
    "xoxs-",
    "glpat-",
];

/// Markers of credential or login-challenge material anywhere in a stream, after whitespace is
/// removed and letters are lower-cased.
const AUTH_MARKERS: [&str; 41] = [
    "auth.openai.com",
    "claude.ai",
    "claude.com",
    "console.anthropic.com",
    "/codex/device",
    "/login/device",
    "one-timecode",
    "onetimecode",
    "usercode",
    "user_code",
    "user-code",
    "devicecode",
    "device_code",
    "device-code",
    "verificationurl",
    "verification_url",
    "verificationuri",
    "verification_uri",
    "authurl",
    "auth_url",
    "authorizationurl",
    "authorization_url",
    "authorizationuri",
    "authorization_uri",
    "accesstoken",
    "access_token",
    "refreshtoken",
    "refresh_token",
    "idtoken",
    "id_token",
    "codeverifier",
    "code_verifier",
    "codechallenge",
    "code_challenge",
    "authorization:bearer",
    "/oauth/authorize",
    "/oauth/authorization",
    "/authorize?",
    "?code=",
    "&code=",
    "#code=",
];

/// A hex run, or a base64 run mixing upper case, lower case and digits, at least this long looks
/// like a key or token.
const MIN_SECRET_RUN: usize = 32;

/// A hex run mixing letters and digits at least this long looks like a key or token.
const MIN_MIXED_HEX_RUN: usize = 20;

/// A run of lower-case letters and digits, holding both, at least this long looks like a key or
/// token.
const MIN_LOWER_RUN: usize = 40;

/// Two words joined by one space are judged as one when both are at least this long: a secret
/// wrapped or pasted with a space in it.
const MIN_JOINED_WORD: usize = 16;

/// The lengths of a git object id (SHA-1) and a SHA-256 digest: a word of exactly this many
/// lowercase hex digits is the id or digest `git` and `af` print, never a secret.
const OBJECT_ID_LENGTHS: [usize; 2] = [40, 64];

/// The shortest header and signature a [`json_web_token`] has: shorter runs are ordinary text.
const MIN_JWT_SEGMENT: usize = 16;

/// One Provider-authored line is at most this many characters, plus an ellipsis.
pub const MAX_CLI_LINE_CHARS: usize = 240;

/// Whether native output carries credential or login-challenge material, so that no part of it
/// may be quoted in a diagnostic.
pub fn carries_auth_material(bytes: &[u8]) -> bool {
    // This is a conservative privacy filter, not endpoint authorization. On a failed
    // invocation even a query-free official device URL can travel beside a one-time code.
    // Ignore case and terminal whitespace/wrapping; the capture is replaced as a whole,
    // never reconstructed into a URL or treated as a usable challenge.
    let raw = String::from_utf8_lossy(bytes);
    if has_token_param(&raw) {
        return true;
    }
    let text: String = raw
        .chars()
        .filter(|character| !character.is_ascii_whitespace())
        .map(|character| character.to_ascii_lowercase())
        .collect();
    let text = without_documentation_hosts(&text);
    AUTH_MARKERS.iter().any(|marker| text.contains(marker))
}

fn has_code_comparison_prefix(before: &str) -> bool {
    if before.ends_with("&&") || before.ends_with("||") || before.ends_with('(') {
        return true;
    }
    let word_start = before
        .as_bytes()
        .iter()
        .rposition(|b| !(b.is_ascii_alphanumeric() || *b == b'_'))
        .map_or(0, |pos| pos + 1);
    let prev = &before[word_start..];
    matches!(prev, "if" | "while" | "return" | "match")
}

fn is_safe_non_literal_comparison_rhs(rhs: &str) -> bool {
    if rhs.is_empty() || rhs.contains(['"', '\'', '`']) {
        return false;
    }
    let expr = rhs
        .strip_prefix("&mut ")
        .or_else(|| rhs.strip_prefix('&'))
        .or_else(|| rhs.strip_prefix('*'))
        .or_else(|| rhs.strip_prefix('!'))
        .unwrap_or(rhs)
        .trim();
    if expr.is_empty() {
        return false;
    }
    let is_alpha_ident = |s: &str| {
        !s.is_empty()
            && !matches!(
                s.to_ascii_lowercase().as_str(),
                "true" | "false" | "null" | "nil" | "undefined" | "nan" | "inf"
            )
            && s.as_bytes()
                .iter()
                .all(|b| b.is_ascii_alphabetic() || *b == b'_')
    };
    if is_alpha_ident(expr) {
        return true;
    }
    if expr.contains("::") {
        return expr.split("::").all(is_alpha_ident);
    }
    if let Some((recv, rest)) = expr.split_once('.') {
        if !is_alpha_ident(recv) {
            return false;
        }
        let member = rest.strip_suffix("()").unwrap_or(rest);
        return is_alpha_ident(member);
    }
    false
}

/// Match `token=<value>` (including whitespace-wrapped URL/header/env forms like `?to\nken=secret`
/// and spaced assignments like `token = secret123`) while avoiding false positives on source-code
/// declarations (`let token = ...`, `const token = ...`, `var token = ...`) and equality checks
/// (`token == ...`).
fn has_token_param(raw: &str) -> bool {
    let mut compact = Vec::with_capacity(raw.len());
    let mut orig_offsets = Vec::with_capacity(raw.len());
    for (idx, byte) in raw.bytes().enumerate() {
        if !byte.is_ascii_whitespace() {
            compact.push(byte.to_ascii_lowercase());
            orig_offsets.push(idx);
        }
    }
    let needle = b"token=";
    if compact.len() < needle.len() {
        return false;
    }
    for at in 0..=compact.len() - needle.len() {
        if &compact[at..at + needle.len()] != needle {
            continue;
        }
        let raw_start = orig_offsets[at];
        let raw_bytes = raw.as_bytes();
        let eq_raw = orig_offsets[at + needle.len() - 1];
        let ident_start = raw_bytes[..raw_start]
            .iter()
            .rposition(|b| !(b.is_ascii_alphanumeric() || *b == b'_'))
            .map_or(0, |pos| pos + 1);
        // Skip code equality comparisons (`token == ...`) without discarding URL/query/assignment
        // token parameters whose value starts with `=` (e.g. `?token==secret`, `?\ntoken ==secret`,
        // `token ==secret`, or `token = =secret`).
        let compact_ident_start = compact[..at]
            .iter()
            .rposition(|b| !(b.is_ascii_alphanumeric() || *b == b'_'))
            .map_or(0, |pos| pos + 1);
        let prefix_compact = &compact[..compact_ident_start];
        let has_url_context =
            prefix_compact.contains(&b'?') || prefix_compact.windows(3).any(|w| w == b"://");
        let is_url_query_param = compact_ident_start > 0
            && (matches!(compact[compact_ident_start - 1], b'?' | b'#')
                || (compact[compact_ident_start - 1] == b'&'
                    && (has_url_context
                        || !(ident_start > 0
                            && raw_bytes[ident_start - 1] == b'&'
                            && (ident_start < 2
                                || raw_bytes[ident_start - 2].is_ascii_whitespace()
                                || matches!(
                                    raw_bytes[ident_start - 2],
                                    b'(' | b'[' | b'{' | b',' | b'!'
                                ))))));
        let is_adjacent_eq = raw_bytes.get(eq_raw + 1) == Some(&b'=');
        let has_both_eq_spaces = eq_raw > 0
            && raw_bytes[eq_raw - 1].is_ascii_whitespace()
            && raw_bytes
                .get(eq_raw + 2)
                .is_some_and(u8::is_ascii_whitespace);
        if is_adjacent_eq && !is_url_query_param && has_both_eq_spaces {
            let before_ident = raw[..ident_start].trim_end();
            let before_ident = before_ident
                .strip_suffix("&mut")
                .or_else(|| before_ident.strip_suffix('&'))
                .or_else(|| before_ident.strip_suffix('*'))
                .unwrap_or(before_ident)
                .trim_end();
            let has_code_comparison_ctx = has_code_comparison_prefix(before_ident);
            let after_eq2 = &raw[eq_raw + 2..];
            let line = after_eq2.split(['\n', '\r']).next().unwrap_or("");
            let line = line.split("//").next().unwrap_or(line);
            let line = line.split("/*").next().unwrap_or(line);
            let line = line.split('#').next().unwrap_or(line);
            let rhs = line.split(['{', ';', ',', ']']).next().unwrap_or(line);
            let rhs = rhs.split("&&").next().unwrap_or(rhs);
            let rhs = rhs.split("||").next().unwrap_or(rhs).trim();
            let rhs = if !rhs.contains('(') {
                rhs.trim_end_matches(')').trim()
            } else {
                rhs
            };
            if has_code_comparison_ctx && is_safe_non_literal_comparison_rhs(rhs) {
                continue;
            }
        }
        // Skip source-code variable declarations (`let token = identity(...)`,
        // `let worker_token = token.clone();`) ONLY when terminated by `;` and the RHS is a
        // bounded code call/path that cannot conceal a token literal (no quotes, no digits in
        // callee, either `ident(...)`, `Path::fn(...)`, or zero-arg `receiver.method()`, with
        // balanced closing `)` before `;`). Ambiguous or literal assignments fail closed.
        let before = &raw_bytes[..ident_start];
        if before.last().is_some_and(u8::is_ascii_whitespace) {
            let trimmed = before.trim_ascii_end();
            let word_start = trimmed
                .iter()
                .rposition(|b| !(b.is_ascii_alphanumeric() || *b == b'_'))
                .map_or(0, |pos| pos + 1);
            let prev_word = &trimmed[word_start..];
            let is_decl = prev_word.eq_ignore_ascii_case(b"let")
                || prev_word.eq_ignore_ascii_case(b"mut")
                || prev_word.eq_ignore_ascii_case(b"const")
                || prev_word.eq_ignore_ascii_case(b"var");
            if is_decl {
                let after_eq = &raw[eq_raw + 1..];
                let line = after_eq.split(['\n', '\r']).next().unwrap_or("");
                let line = line.split("//").next().unwrap_or(line);
                let line = line.split("/*").next().unwrap_or(line);
                let line = line.split('#').next().unwrap_or(line);
                if let Some((stmt, _)) = line.split_once(';') {
                    let rhs = stmt.trim();
                    let has_quotes = rhs.contains('"') || rhs.contains('\'') || rhs.contains('`');
                    let is_alpha_ident = |s: &str| {
                        !s.is_empty()
                            && s.as_bytes()
                                .iter()
                                .all(|b| b.is_ascii_alphabetic() || *b == b'_')
                    };
                    let body = rhs.strip_suffix('?').unwrap_or(rhs);
                    let safe_call_arg = |arg: &str| {
                        let arg = arg.trim();
                        let arg = arg
                            .strip_prefix("&mut ")
                            .or_else(|| arg.strip_prefix('&'))
                            .or_else(|| arg.strip_prefix('*'))
                            .unwrap_or(arg)
                            .trim();
                        if is_alpha_ident(arg) {
                            true
                        } else if arg.contains("::") {
                            arg.split("::").all(is_alpha_ident)
                        } else {
                            arg.split_once('.').is_some_and(|(recv, field)| {
                                recv == "self" && is_alpha_ident(field)
                            })
                        }
                    };
                    let safe_call_args = |args: &str| {
                        let args = args.trim();
                        args.is_empty() || args.split(',').all(safe_call_arg)
                    };
                    let is_call = body
                        .strip_suffix(')')
                        .and_then(|s| s.split_once('('))
                        .is_some_and(|(callee, args)| {
                            let callee = callee.trim_start_matches(['&', '*']);
                            if is_alpha_ident(callee) {
                                safe_call_args(args)
                            } else if callee.contains("::") {
                                callee.split("::").all(is_alpha_ident) && safe_call_args(args)
                            } else if args.trim().is_empty() {
                                callee.split_once('.').is_some_and(|(recv, method)| {
                                    is_alpha_ident(recv) && is_alpha_ident(method)
                                })
                            } else {
                                false
                            }
                        });
                    let is_scoped_path = body.contains("::")
                        && !body.contains('.')
                        && body.split("::").all(is_alpha_ident);
                    if !has_quotes && (is_call || is_scoped_path) {
                        continue;
                    }
                }
            }
        }
        return true;
    }
    false
}

/// The documentation hosts of the two Providers. A refusal or an error that links its own
/// documentation carries no credential for that link (ADR-0208): the host alone is never a
/// reason to withhold the capture. The same host on a login, OAuth, device or key path still is.
const DOCUMENTATION_HOSTS: [&str; 4] = [
    "platform.claude.com",
    "docs.claude.com",
    "docs.anthropic.com",
    "platform.openai.com",
];

/// The paths of a documentation host that are login or credential pages, not documentation.
const CREDENTIAL_PATHS: [&str; 7] = [
    "/login",
    "/oauth",
    "/authorize",
    "/device",
    "/settings/keys",
    "/api-keys",
    "/account/api-keys",
];

/// `text` with every documentation host that does not lead a credential path masked, so that a
/// marker such as `claude.com` no longer matches inside it. Every other marker still applies to
/// the whole text, a `?code=` in a documentation URL among them.
fn without_documentation_hosts(text: &str) -> std::borrow::Cow<'_, str> {
    if !DOCUMENTATION_HOSTS.iter().any(|host| text.contains(host)) {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut masked = text.to_owned();
    for host in DOCUMENTATION_HOSTS {
        let mut from = 0;
        while let Some(at) = masked[from..].find(host).map(|at| at + from) {
            let after = &masked[at + host.len()..];
            if CREDENTIAL_PATHS.iter().any(|path| after.starts_with(path)) {
                from = at + host.len();
                continue;
            }
            masked.replace_range(at..at + host.len(), "documentation-host");
            from = at + "documentation-host".len();
        }
    }
    std::borrow::Cow::Owned(masked)
}

/// Whether one line of Provider text looks like credential material, so that none of it may be
/// printed: a key, token, secret, password, credential or auth assignment (`API_KEY=…`,
/// `"refresh_token": "…"`, `password: …`, any case and any prefix) or a password followed by a
/// value after whitespace (`--password hunter2`, `login alice password hunter2`), `mysql -u … -p…`,
/// a URL carrying a password or an `http(s)` user (`https://alice:hunter2@host`), `Bearer` and
/// a token, an `Authorization` header, a token prefix (`sk-`, `sk-ant-`, `sk-proj-`, `ghp_`,
/// `xoxb-`, …), an AWS access key id, a [`secret_run`], a JSON Web Token, a device code beside
/// the word `code`, the account a login holds, login-challenge material, or two long words joined
/// by one space that pass for one of these together. A run of letters alone is a word, an option
/// or a path segment (`--dangerously-bypass-approvals-…`, `/Users/alice/projects/af`), and a git
/// object id or a SHA-256 digest (`sha256:` and 64 hex) is an identity, never a secret; both pass.
/// High-precision credential check for structured model outputs (such as code patches and
/// reviews) where ordinary source-code identifiers like `tokens: u64` or `key: &str` must
/// not be rejected as secret assignments, while explicit passwords, wrapped tokens, and all
/// other high-precision credential detectors remain enforced.
pub fn looks_like_embedded_credential(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    password_assignment(&lower)
        || mysql_password(&lower)
        || url_userinfo(&lower)
        || bearer_token(&lower)
        || authorization_header(&lower)
        || token_prefix(&lower)
        || aws_access_key(line)
        || secret_run(line)
        || json_web_token(line)
        || device_code(line, &lower)
        || ACCOUNT_PHRASES.iter().any(|phrase| lower.contains(phrase))
        || carries_auth_material(line.as_bytes())
        || joined_words(line)
}

pub fn looks_like_credential(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    secret_assignment(&lower) || looks_like_embedded_credential(line)
}

/// Whether a JSON member name, or an assignment's name, matches the secret-name rule: it holds
/// `key`, `token`, `secret`, `password`, `passwd`, `passphrase`, `credential` or `auth`, or has
/// `pw` as a whole segment, in any case.
pub fn secret_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    SECRET_NAME_PARTS.iter().any(|part| lower.contains(part))
        || lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|segment| SECRET_NAME_SEGMENTS.contains(&segment))
}

/// Whether a JSON member *name* itself passes for a credential under the value rules: a token
/// prefix, a JSON Web Token or a long secret run.
pub fn name_is_credential(name: &str) -> bool {
    token_prefix(&name.to_ascii_lowercase()) || secret_run(name) || json_web_token(name)
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')
}

/// After a name: an optional closing quote, `=` or `:`, an optional opening quote, and a value.
fn assigned_after(rest: &str) -> bool {
    let rest = rest.strip_prefix(['"', '\'']).unwrap_or(rest).trim_start();
    let Some(value) = rest.strip_prefix(['=', ':']) else {
        return false;
    };
    let value = value.trim_start();
    let value = value.strip_prefix(['"', '\'']).unwrap_or(value);
    value
        .chars()
        .next()
        .is_some_and(|c| !c.is_whitespace() && !matches!(c, '"' | '\'' | '=' | ':'))
}

/// After a password name: whitespace, then a value that is neither an option nor a word of prose.
fn spaced_value(rest: &str) -> bool {
    let value = rest.trim_start();
    if value.len() == rest.len() {
        return false;
    }
    let word = value.split_whitespace().next().unwrap_or_default();
    let bare = word.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | '.' | ';' | ')'));
    !bare.is_empty()
        && !word.starts_with("--")
        && !matches!(word.chars().next(), Some('=' | ':'))
        && !PROSE_AFTER_PASSWORD.contains(&bare)
}

fn is_password_name(name: &str) -> bool {
    SPACED_SECRET_NAME_PARTS
        .iter()
        .any(|part| name.contains(part))
        || name
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|segment| SECRET_NAME_SEGMENTS.contains(&segment))
}

fn password_assignment(lower: &str) -> bool {
    let mut rest = lower;
    while let Some(start) = rest.find(is_name_char) {
        let after_start = &rest[start..];
        let end = after_start
            .find(|c: char| !is_name_char(c))
            .unwrap_or(after_start.len());
        let (name, after) = after_start.split_at(end);
        if is_password_name(name) && (assigned_after(after) || spaced_value(after)) {
            return true;
        }
        rest = after;
    }
    false
}

fn secret_assignment(lower: &str) -> bool {
    let mut rest = lower;
    while let Some(start) = rest.find(is_name_char) {
        let after_start = &rest[start..];
        let end = after_start
            .find(|c: char| !is_name_char(c))
            .unwrap_or(after_start.len());
        let (name, after) = after_start.split_at(end);
        if secret_name(name) && assigned_after(after) {
            return true;
        }
        if is_password_name(name) && spaced_value(after) {
            return true;
        }
        rest = after;
    }
    false
}

/// A MySQL-style command line: a user option (`-u NAME`, `-uNAME`, `--user`) beside a password
/// written into its short option (`-phunter2`).
fn mysql_password(lower: &str) -> bool {
    let words: Vec<&str> = lower.split_whitespace().collect();
    let short = |word: &str, option: &str| word.starts_with(option) && !word.starts_with("--");
    words
        .iter()
        .any(|word| short(word, "-u") || *word == "--user" || word.starts_with("--user="))
        && words
            .iter()
            .any(|word| short(word, "-p") && word.len() > "-p".len())
}

/// A URL whose authority carries a password (`scheme://user:password@host`), or any user at all
/// in an `http` or `https` URL, where a user name is how a token travels.
fn url_userinfo(lower: &str) -> bool {
    lower.match_indices("://").any(|(at, separator)| {
        let scheme_start = lower[..at]
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-')))
            .map_or(0, |index| index + 1);
        let scheme = &lower[scheme_start..at];
        let rest = &lower[at + separator.len()..];
        let end = rest
            .find(|c: char| c.is_whitespace() || "/?#\"'<>`".contains(c))
            .unwrap_or(rest.len());
        let Some((userinfo, _host)) = rest[..end].rsplit_once('@') else {
            return false;
        };
        match userinfo.split_once(':') {
            Some((_, password)) => !password.is_empty(),
            None => !userinfo.is_empty() && matches!(scheme, "http" | "https"),
        }
    })
}

fn bearer_token(lower: &str) -> bool {
    lower.match_indices("bearer").any(|(at, word)| {
        let after = &lower[at + word.len()..];
        // `Bearer TOKEN`, and the header's name spelled as a label: `Bearer: TOKEN`.
        let token = after.strip_prefix([':', '=']).unwrap_or(after).trim_start();
        token.len() < after.len()
            && token
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || "-._~+/".contains(c))
    })
}

fn authorization_header(lower: &str) -> bool {
    lower.match_indices("authorization").any(|(at, word)| {
        let rest = &lower[at + word.len()..];
        let rest = rest.strip_prefix(['"', '\'']).unwrap_or(rest).trim_start();
        rest.starts_with([':', '='])
    })
}

fn token_prefix(lower: &str) -> bool {
    TOKEN_PREFIXES.iter().any(|prefix| {
        lower.match_indices(prefix).any(|(at, _)| {
            let starts_word = lower[..at]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric());
            starts_word
                && lower[at + prefix.len()..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric())
        })
    })
}

/// An AWS access key id: `AKIA` (or `ASIA`, a temporary one) and 16 upper-case letters or
/// digits, as a whole word.
fn aws_access_key(line: &str) -> bool {
    ["AKIA", "ASIA"].iter().any(|prefix| {
        line.match_indices(prefix).any(|(at, _)| {
            let rest = &line[at + prefix.len()..];
            let run = rest
                .find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit()))
                .unwrap_or(rest.len());
            starts_word(line, at)
                && run == 16
                && !rest[run..].starts_with(|c: char| c.is_ascii_alphanumeric())
        })
    })
}

/// Whether nothing alphanumeric precedes byte `at` of `line`.
fn starts_word(line: &str, at: usize) -> bool {
    line[..at]
        .chars()
        .next_back()
        .is_none_or(|c| !c.is_ascii_alphanumeric())
}

/// A git object id or a SHA-256 digest: exactly one of the [`OBJECT_ID_LENGTHS`] in lowercase
/// hex digits.
fn object_id(run: &str) -> bool {
    OBJECT_ID_LENGTHS.contains(&run.len()) && is_lower_hex(run)
}

/// `line` with every git object id and SHA-256 digest that stands alone between characters that
/// are not letters or digits (`sha256:…`, `commit …`, `blobs/…/x`) blanked out, so that no
/// run rule judges an identity, or an identity joined to its neighbours, as a secret.
fn without_object_ids(line: &str) -> std::borrow::Cow<'_, str> {
    let mut masked: Option<String> = None;
    let mut start = 0;
    for (index, c) in line.char_indices().chain([(line.len(), ' ')]) {
        if c.is_ascii_alphanumeric() {
            continue;
        }
        if object_id(&line[start..index]) {
            masked
                .get_or_insert_with(|| line.to_string())
                .replace_range(start..index, &" ".repeat(index - start));
        }
        start = index + c.len_utf8();
    }
    masked.map_or(std::borrow::Cow::Borrowed(line), std::borrow::Cow::Owned)
}

/// A run of [`MIN_SECRET_RUN`] or more hexadecimal characters, or of [`MIN_MIXED_HEX_RUN`] or
/// more mixing letters and digits; a run of [`MIN_SECRET_RUN`] or more characters of the base64
/// and base64url alphabet (`A-Z`, `a-z`, `0-9`, `+`, `/`, `=`, `_`, `-`) holding at least one
/// upper-case letter, one lower-case letter and one digit; or a run of [`MIN_LOWER_RUN`] or more
/// lower-case letters and digits holding both. A git object id or a SHA-256 digest standing
/// alone is none of these.
fn secret_run(line: &str) -> bool {
    let line = without_object_ids(line);
    let mixed = |run: &str| {
        run.contains(|c: char| c.is_ascii_digit())
            && run.contains(|c: char| c.is_ascii_alphabetic())
    };
    let hex_run = line
        .split(|c: char| !c.is_ascii_hexdigit())
        .any(|run| run.len() >= MIN_SECRET_RUN || (run.len() >= MIN_MIXED_HEX_RUN && mixed(run)));
    let lower_run = || {
        line.split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit()))
            .any(|run| run.len() >= MIN_LOWER_RUN && mixed(run))
    };
    hex_run
        || lower_run()
        || line
            .split(|c: char| !is_base64_char(c))
            .filter(|run| run.len() >= MIN_SECRET_RUN)
            .any(|run| {
                run.contains(|c: char| c.is_ascii_uppercase())
                    && run.contains(|c: char| c.is_ascii_lowercase())
                    && run.contains(|c: char| c.is_ascii_digit())
            })
}

/// A device code (`ABCD-EFGH`, `WDJB-MJHT`: two groups of four to six upper-case letters or
/// digits, with at least one letter) on a line that says `code`.
fn device_code(line: &str, lower: &str) -> bool {
    let group = |part: &str| {
        (4..=6).contains(&part.len())
            && part
                .bytes()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
    };
    lower.contains("code")
        && line
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
            .any(|word| {
                word.split_once('-').is_some_and(|(first, second)| {
                    group(first) && group(second) && word.bytes().any(|b| b.is_ascii_uppercase())
                })
            })
}

/// Two words joined by one space that pass for a credential together: a token prefix left
/// dangling before the rest of its token (`sk- ant-api03-…`), or two words of the base64
/// alphabet, neither a path, each at least [`MIN_JOINED_WORD`] long, that make one secret run,
/// token, access key id or JSON Web Token. A git object id or a digest is never joined.
fn joined_words(line: &str) -> bool {
    let words: Vec<&str> = line.split(' ').collect();
    words.windows(2).any(|pair| {
        let (first, second) = (pair[0], pair[1]);
        let lower = first.to_ascii_lowercase();
        let dangling = TOKEN_PREFIXES.iter().any(|prefix| {
            lower.strip_suffix(prefix).is_some_and(|before| {
                before
                    .chars()
                    .next_back()
                    .is_none_or(|c| !c.is_ascii_alphanumeric())
            })
        });
        if dangling && second.starts_with(|c: char| c.is_ascii_alphanumeric()) {
            return true;
        }
        let joinable = |word: &str| {
            word.len() >= MIN_JOINED_WORD
                && !word.starts_with(['/', '.', '~'])
                && word.chars().all(is_base64_char)
                && without_object_ids(word).trim().len() == word.len()
        };
        if !joinable(first) || !joinable(second) {
            return false;
        }
        let joined = format!("{first}{second}");
        token_prefix(&joined.to_ascii_lowercase())
            || aws_access_key(&joined)
            || secret_run(&joined)
            || json_web_token(&joined)
    })
}

fn is_base64_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=' | '_' | '-')
}

fn is_base64url_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-')
}

/// A JSON Web Token: three non-empty runs of the base64url alphabet (`A-Z`, `a-z`, `0-9`, `_`,
/// `-`, and the standard alphabet's `+` and `/`) joined by single dots, the first starting with
/// `eyJ` (a base64url-encoded `{"`) and at least [`MIN_JWT_SEGMENT`] long, not preceded by a
/// base64url character; the signature may be short, but not empty.
fn json_web_token(line: &str) -> bool {
    // Every alphabet character is ASCII, so each run ends on a character boundary.
    let run = |from: &str| {
        from.find(|c: char| !(is_base64url_char(c) || matches!(c, '+' | '/')))
            .unwrap_or(from.len())
    };
    line.match_indices("eyJ").any(|(at, _)| {
        if line[..at]
            .chars()
            .next_back()
            .is_some_and(is_base64url_char)
        {
            return false;
        }
        let rest = &line[at..];
        let header = run(rest);
        let Some(rest) = rest[header..].strip_prefix('.') else {
            return false;
        };
        let payload = run(rest);
        let Some(rest) = rest[payload..].strip_prefix('.') else {
            return false;
        };
        header >= MIN_JWT_SEGMENT && payload > 0 && run(rest) > 0
    })
}

/// One line of Provider text made safe to print: terminal escapes and control characters
/// removed, whitespace collapsed, the length bounded, and the whole line replaced by
/// [`WITHHELD_LINE`] when it [`looks_like_credential`].
pub fn bounded_cli_line(line: &str) -> String {
    let mut plain = String::with_capacity(line.len().min(MAX_CLI_LINE_CHARS * 4));
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // A CSI sequence ends at its first final byte; any other escape drops one character.
            if chars.next() == Some('[') {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
        } else if c.is_control() {
            plain.push(' ');
        } else {
            plain.push(c);
        }
    }
    let collapsed = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    // Judged whole, before the bound could cut a secret into an innocent-looking prefix.
    if looks_like_credential(&collapsed) {
        return WITHHELD_LINE.to_string();
    }
    if collapsed.chars().count() <= MAX_CLI_LINE_CHARS {
        return collapsed;
    }
    let mut bounded: String = collapsed.chars().take(MAX_CLI_LINE_CHARS).collect();
    bounded.push('…');
    bounded
}

/// Lowercase hexadecimal digits only, at least one.
pub fn is_lower_hex(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostic_line_is_sanitized_and_bounded_by_unicode_characters() {
        let plain = "é".repeat(MAX_CLI_LINE_CHARS - "error: ".len());
        let input = format!(" \x1b[31merror:\x1b[0m\t{plain}é\u{2003}more\x07");
        assert_eq!(bounded_cli_line(&input), format!("error: {plain}…"));
    }

    #[test]
    fn diagnostic_line_is_judged_before_it_is_bounded() {
        let plain = "é".repeat(MAX_CLI_LINE_CHARS);
        let input = format!("{plain} API_KEY=synthetic-fixture");
        assert_eq!(bounded_cli_line(&input), WITHHELD_LINE);
    }
}

#[cfg(test)]
mod embedded_credential_tests {
    use super::*;

    #[test]
    fn embedded_credential_allows_rust_code_identifiers_and_rejects_real_secrets() {
        assert!(!looks_like_embedded_credential("    tokens: round.tokens,"));
        assert!(!looks_like_embedded_credential("    pub tokens: u64,"));
        assert!(!looks_like_embedded_credential("    key: &str,"));
        assert!(!looks_like_embedded_credential(
            r#"data: {"text":"{"patch":"+    tokens: 0,\n"}"}"#
        ));

        assert!(looks_like_embedded_credential(
            "Authorization: Bearer secret-value"
        ));
        assert!(looks_like_embedded_credential(
            "token = sk-proj-1234567890abcdef"
        ));
        assert!(looks_like_embedded_credential(
            "ghp_1234567890abcdef1234567890abcdef1234"
        ));
        assert!(looks_like_embedded_credential(
            "https://alice:hunter2@example.com/repo"
        ));
        assert!(looks_like_embedded_credential(
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abc123def456"
        ));
        assert!(looks_like_embedded_credential("sk- ant-api03-Xy7kL9mN2pQ4"));
        assert!(looks_like_embedded_credential("password: hunter2"));
        assert!(looks_like_embedded_credential(
            "login alice password hunter2"
        ));
        assert!(looks_like_embedded_credential("DB_PW=hunter2"));
    }

    #[test]
    fn carries_auth_material_allows_rust_token_bindings_and_catches_token_params() {
        assert!(!carries_auth_material(
            b"let token = identity(&self.run_id, self.epoch, base, changes);"
        ));
        assert!(!carries_auth_material(
            b"let worker_token = token.clone();\nif token == expected {}\nif &token == expected {}\nif token == self.expected {}\nif token == other.as_str() {}"
        ));
        assert!(carries_auth_material(
            b"if token == \"c2VjcmV0MTIzNDU2\" {}"
        ));
        assert!(carries_auth_material(b"if token == 'secret_value' {}"));
        assert!(carries_auth_material(b"if token == `secret_value` {}"));
        assert!(carries_auth_material(b"if token == b\"secret_value\" {}"));
        assert!(carries_auth_material(b"if token == c2VjcmV0MTIzNDU2 {}"));
        assert!(carries_auth_material(b"token == secret\n"));
        assert!(carries_auth_material(b"token == abcdefghijklmnop\n"));
        assert!(carries_auth_material(b"if token == true {}"));
        assert!(carries_auth_material(b"if token == false {}"));
        assert!(carries_auth_material(b"if token == null {}"));
        assert!(carries_auth_material(
            b"if token == Some(\"c2VjcmV0MTIzNDU2\") {}"
        ));
        assert!(carries_auth_material(b"token=0123456789abcdefghij\n"));
        assert!(carries_auth_material(b"token = secret123\n"));
        assert!(carries_auth_material(b"token = =secret\n"));
        assert!(carries_auth_material(b"token ==secret\n"));
        assert!(carries_auth_material(b"let token = secret123;\n"));
        assert!(carries_auth_material(b"let token = abc.def.ghi;\n"));
        assert!(carries_auth_material(
            b"let token = abc.def.ghi(production);\n"
        ));
        assert!(carries_auth_material(b"let token = wrap(abc.def.ghi);\n"));
        assert!(carries_auth_material(b"let token = parse(abc.def.ghi);\n"));
        assert!(carries_auth_material(
            b"let token = wrap(base, abc.def.ghi);\n"
        ));
        assert!(carries_auth_material(b"let token = wrap(secret123);\n"));
        assert!(carries_auth_material(
            b"let token = abc.def.ghi // (production)\n"
        ));
        assert!(carries_auth_material(
            b"let token = abc.def.ghi (production)\n"
        ));
        assert!(carries_auth_material(b"const token = secret123.example;\n"));
        assert!(carries_auth_material(b"const token = \"secret123\";\n"));
        assert!(carries_auth_material(
            b"https://example.com/cb?to\nken=secret123"
        ));
        assert!(carries_auth_material(
            b"https://example.com/cb?token=secret123"
        ));
        assert!(carries_auth_material(
            b"https://example.com/callback?token==secret"
        ));
        assert!(carries_auth_material(
            b"https://example.com/callback?a=1&token==secret"
        ));
        assert!(carries_auth_material(
            b"https://example.com/?\ntoken ==secret123"
        ));
        assert!(carries_auth_material(
            b"https://example.com/?\ntoken == secret123"
        ));
        assert!(carries_auth_material(
            b"https://example.com/cb?a=1 &token == secret"
        ));
        assert!(carries_auth_material(b"access_token=FIXTURE_SECRET\n"));
        assert!(carries_auth_material(b"refresh_token=FIXTURE_SECRET\n"));
    }
}
