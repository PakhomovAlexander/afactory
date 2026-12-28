//! Structured Telemetry redaction and the shared credential rules from `af-redact`
//! (ADR-0153 clause 6).
//!
//! Provider-authored text reaches human output only through [`bounded_cli_line`]: terminal
//! escapes and control characters removed, whitespace collapsed, the line judged whole and
//! replaced by the af-authored [`WITHHELD_LINE`] when it [`looks_like_credential`], and only then
//! bounded. Telemetry adds three things:
//!
//! - **Typed fields.** A digest, an id, a counter, a timestamp or an enumerated value the kernel
//!   produced and validated is written as a typed field and never passes the heuristic, which
//!   would otherwise withhold every digest as a 32-hex run. An identity is exempt only when it
//!   is exactly one of the kernel's grammars ([`is_kernel_identity`]) in an identity position
//!   the record declares; [`is_canonical_decimal`] validates counters. A value that fails is
//!   untrusted text.
//! - **Text, per line.** [`Redactor::text`] replaces every line that looks like a credential by
//!   [`WITHHELD_LINE`], Provider grant values by `<grant:NAME>` and the home prefix by `~`.
//! - **JSON, key-aware and recursive.** [`Redactor::json`] keeps a document parseable: a member
//!   whose name matches the secret-name rule has its value replaced by [`WITHHELD`] whatever it
//!   is; an object holding a member whose *name* passes for a credential (a token prefix, a JSON
//!   Web Token, a long secret run) becomes the string [`WITHHELD`] as a whole, because a name
//!   cannot be rewritten into one an untrusted document could not also carry; every remaining
//!   string and number is judged whole by the value rules.
//!
//! Every rule change bumps [`REDACTION_VERSION`], so a reader can tell which rules a blob passed.

use std::collections::BTreeMap;

use serde_json::Value;

pub use af_redact::{
    MAX_CLI_LINE_CHARS, SECRET_NAME_PARTS, WITHHELD_LINE, bounded_cli_line, carries_auth_material,
    is_lower_hex, looks_like_credential, name_is_credential, prompt_carries_auth_material,
    secret_name,
};

/// The version of these rules a blob records (`af/TelemetryBlob@1` `redaction`).
pub const REDACTION_VERSION: &str = "af-redact/2";

/// What stands in place of a JSON value, or a whole JSON object, that the rules withheld.
pub const WITHHELD: &str = "[withheld]";

/// What stands in place of a line too long to be judged whole: it is never cut, only withheld.
pub const OVERSIZED_LINE: &str = "[line withheld: too long to judge whole]";

// ------------------------------------------------------------------------------------------
// typed fields

/// A digest as af writes one: `sha256:` and 64 lowercase hex digits.
pub fn is_digest(value: &str) -> bool {
    value
        .strip_prefix("sha256:")
        .is_some_and(|hex| hex.len() == 64 && is_lower_hex(hex))
}

/// The shape of an identity-like value: a digest, or 1 to 256 characters of
/// `A-Z a-z 0-9 . _ : @ / + -` starting with a letter or digit (run, Task, Attempt, node,
/// segment and span ids, package names as `name@version`). The shape alone earns no exemption
/// from the credential rules (`sk-proj-…` has it): only [`is_kernel_identity`] in an identity
/// position does.
pub fn is_identity(value: &str) -> bool {
    is_digest(value)
        || (!value.is_empty()
            && value.len() <= 256
            && value.as_bytes()[0].is_ascii_alphanumeric()
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._:@/+-".contains(&byte)))
}

/// The fixed lengths of the lowercase-hex ids the kernel and this crate produce: span ids and
/// `af.corr` (16), Store event ids (26), trace ids (32), Store ids and bare SHA-256 digests (64).
pub const KERNEL_HEX_LENGTHS: [usize; 4] = [16, 26, 32, 64];

/// Whether `value` is exactly one of the kernel's identity grammars, the only values the typed
/// identity exemption keeps:
///
/// - a digest, `sha256:` and 64 lowercase hex digits, and a Task's run id, `task:` and a digest;
/// - a lowercase-hex id of one of the [`KERNEL_HEX_LENGTHS`];
/// - a segment (execution) id, `<started_unix_ms>-<pid>-<nonce>`: at most 20 and 10 decimal
///   digits and 8 lowercase hex digits;
/// - an occurrence id, `<segment_id>:<seq>`;
/// - a decimal ordinal: a canonical decimal of at most `u64`.
///
/// Anything else, `sk-proj-…` and every other identity-shaped string included, is untrusted text
/// and judged whole by the credential rules.
pub fn is_kernel_identity(value: &str) -> bool {
    is_digest(value)
        || value.strip_prefix("task:").is_some_and(is_digest)
        || (KERNEL_HEX_LENGTHS.contains(&value.len()) && is_lower_hex(value))
        || is_kernel_segment_id(value)
        || value
            .rsplit_once(':')
            .is_some_and(|(segment, seq)| is_kernel_segment_id(segment) && is_ordinal(seq))
        || is_ordinal(value)
}

/// A segment id as the writer makes one: `<started_unix_ms>-<pid>-<nonce>`, at most 20 and 10
/// decimal digits and exactly 8 lowercase hex digits.
fn is_kernel_segment_id(value: &str) -> bool {
    let parts: Vec<&str> = value.split('-').collect();
    let digits = |part: &str, max: usize| {
        (1..=max).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_digit())
    };
    parts.len() == 3
        && digits(parts[0], 20)
        && digits(parts[1], 10)
        && parts[2].len() == 8
        && is_lower_hex(parts[2])
}

/// A canonical decimal of at most `u64`.
fn is_ordinal(value: &str) -> bool {
    is_canonical_decimal(value) && value.parse::<u64>().is_ok()
}

/// A canonical unsigned decimal of at most `u128`: `0`, or digits without a leading zero
/// (ADR-0078's `DecimalU128`; timestamps in segments use the same spelling).
pub fn is_canonical_decimal(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|byte| byte.is_ascii_digit())
        && (value == "0" || !value.starts_with('0'))
        && value.parse::<u128>().is_ok()
}

// ------------------------------------------------------------------------------------------
// structured redaction

/// The structured rules with this machine's replacements: Provider grant values become
/// `<grant:NAME>` and the home directory prefix becomes `~`.
///
/// A grant is a path, and a path has more spellings than its bytes: each grant is also replaced
/// where it is written through the home prefix (`~/.claude-work`), as its canonical path (a
/// link resolved, `/var` as `/private/var`), JSON-escaped (`\/Users\/alice\/.claude-work`) or
/// percent-encoded (`%2FUsers%2Falice%2F.claude-work`), and where a path in the text names it
/// through `.`, `..` or repeated separators (`/Users/alice/./.claude-work`).
#[derive(Debug, Clone, Default)]
pub struct Redactor {
    home: Option<String>,
    grants: Vec<(String, String)>,
    /// Every spelling of every grant with the grant's name, longest first.
    spellings: Vec<(String, String)>,
    /// Why the home prefix is unknown, when the environment did not give a usable one.
    home_unknown: Option<String>,
}

impl Redactor {
    /// The rules without replacements.
    pub fn new() -> Self {
        Self::default()
    }

    /// The rules with the current process's `HOME` as the home prefix.
    pub fn for_this_process() -> Self {
        Self::with_home_variable(std::env::var_os("HOME").as_deref())
    }

    /// The rules with `home` (the value of `HOME`) as the home prefix. A value that gives no
    /// usable prefix (unset, not UTF-8, not absolute, or `/`) is never silently dropped: the
    /// redactor says so through [`Self::home_unknown`], and the writer records it as one
    /// `redaction` problem.
    pub fn with_home_variable(home: Option<&std::ffi::OsStr>) -> Self {
        let unknown = |why: &str| Self {
            home_unknown: Some(format!(
                "the home directory is unknown ({why}): home paths are not replaced by `~`"
            )),
            ..Self::default()
        };
        match home.map(std::ffi::OsStr::to_str) {
            None => unknown("HOME is not set"),
            Some(None) => unknown("HOME is not UTF-8"),
            Some(Some(home)) if !home.starts_with('/') => unknown("HOME is not absolute"),
            Some(Some(home)) if home.trim_end_matches('/').is_empty() => unknown("HOME is `/`"),
            Some(Some(home)) => Self::new().with_home(home),
        }
    }

    /// Why the home prefix is unknown, when [`Self::with_home_variable`] got no usable one.
    pub fn home_unknown(&self) -> Option<&str> {
        self.home_unknown.as_deref()
    }

    /// Replace `home` (and everything under it) by `~`.
    pub fn with_home(mut self, home: &str) -> Self {
        let home = home.trim_end_matches('/');
        if home.len() > 1 {
            self.home = Some(home.to_string());
            self.home_unknown = None;
            self.respell();
        }
        self
    }

    /// Replace a Provider grant's value, in every spelling, by `<grant:NAME>`. A value shorter
    /// than three characters would rewrite ordinary text and is ignored.
    pub fn with_grant(mut self, name: &str, value: &str) -> Self {
        if value.len() >= 3 {
            self.grants.push((name.to_string(), value.to_string()));
            self.respell();
        }
        self
    }

    /// The paths a grant names: its value and, for an existing path, its canonical form.
    fn grant_paths(value: &str) -> Vec<String> {
        let mut paths = vec![value.to_string()];
        if value.starts_with('/')
            && let Ok(canonical) = std::fs::canonicalize(value)
            && let Some(canonical) = canonical.to_str()
            && canonical != value
        {
            paths.push(canonical.to_string());
        }
        paths
    }

    fn respell(&mut self) {
        let mut spellings: Vec<(String, String)> = Vec::new();
        for (name, value) in &self.grants {
            for path in Self::grant_paths(value) {
                let mut forms = vec![path.clone()];
                if let Some(home) = &self.home
                    && let Some(rest) = path.strip_prefix(home.as_str())
                    && rest.starts_with('/')
                {
                    forms.push(format!("~{rest}"));
                }
                for form in forms {
                    for spelling in [
                        json_escaped(&form),
                        json_escaped(&form).replace('/', "\\/"),
                        percent_encoded(&form, false),
                        percent_encoded(&form, true),
                        form,
                    ] {
                        if !spellings.iter().any(|(_, known)| *known == spelling) {
                            spellings.push((name.clone(), spelling));
                        }
                    }
                }
            }
        }
        // Longest first, so a grant inside another is never replaced inside it.
        spellings.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then(a.0.cmp(&b.0)));
        self.spellings = spellings;
    }

    /// Grant and home replacements of a string already judged safe.
    pub fn replace(&self, text: &str) -> String {
        let mut text = text.to_string();
        for (name, spelling) in &self.spellings {
            if text.contains(spelling.as_str()) {
                text = text.replace(spelling.as_str(), &format!("<grant:{name}>"));
            }
        }
        if !self.grants.is_empty() {
            text = self.replace_unnormalized_grants(&text);
        }
        if let Some(home) = &self.home {
            let mut out = String::with_capacity(text.len());
            let mut rest = text.as_str();
            while let Some(at) = rest.find(home.as_str()) {
                let after = &rest[at + home.len()..];
                let bounded = after.is_empty() || after.starts_with('/');
                let starts = rest[..at]
                    .chars()
                    .next_back()
                    .is_none_or(|c| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')));
                out.push_str(&rest[..at]);
                out.push_str(if bounded && starts { "~" } else { home });
                rest = after;
            }
            out.push_str(rest);
            text = out;
        }
        text
    }

    /// Every absolute or home-relative path in `text` that is not written in its normal form
    /// (`/./`, `/../`, `//`) and normalizes to a grant, or to a path inside one, has the grant's
    /// part replaced by `<grant:NAME>`. Other text keeps its bytes.
    ///
    /// A path starts wherever a `/` or `~` follows the start of the text, whitespace, a quote,
    /// a bracket or a separator, `=` and `:` included (`path=/…`, `--dir=/…`, `key:/…`), and
    /// ends before the next of them; so a path is found however it is introduced, and each
    /// byte is judged once.
    fn replace_unnormalized_grants(&self, text: &str) -> String {
        let path_char = |c: char| !(c.is_whitespace() || "\"'`<>()[]{},;|=:".contains(c));
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(at) = rest.find(['/', '~']) {
            let starts = rest[..at].chars().next_back().is_none_or(|c| !path_char(c));
            let end = rest[at..]
                .find(|c: char| !path_char(c))
                .map_or(rest.len(), |end| at + end);
            let path = &rest[at..end];
            let replaced = starts.then(|| self.grant_in_unnormalized(path)).flatten();
            out.push_str(&rest[..at]);
            out.push_str(replaced.as_deref().unwrap_or(path));
            rest = &rest[end..];
        }
        out.push_str(rest);
        out
    }

    fn grant_in_unnormalized(&self, path: &str) -> Option<String> {
        let unnormal = path.contains("/./")
            || path.contains("/../")
            || path.contains("//")
            || path.ends_with("/.")
            || path.ends_with("/..");
        if !unnormal {
            return None;
        }
        let absolute = match path.strip_prefix('~') {
            Some(rest) if rest.starts_with('/') => format!("{}{rest}", self.home.as_deref()?),
            Some(_) => return None,
            None => path.to_string(),
        };
        let normal = normalize_path(&absolute);
        self.grants.iter().find_map(|(name, value)| {
            Self::grant_paths(value).into_iter().find_map(|grant| {
                let grant = normalize_path(&grant);
                let rest = normal.strip_prefix(grant.as_str())?;
                (rest.is_empty() || rest.starts_with('/')).then(|| format!("<grant:{name}>{rest}"))
            })
        })
    }

    /// One untrusted string value judged whole: [`WITHHELD`] when it looks like a credential,
    /// else the value with its replacements. The flag says whether it was withheld.
    pub fn value(&self, value: &str) -> (String, bool) {
        if looks_like_credential(value) {
            (WITHHELD.to_string(), true)
        } else {
            (self.replace(value), false)
        }
    }

    /// Untrusted text, per line: each line that looks like a credential becomes
    /// [`WITHHELD_LINE`], the others keep their bytes apart from the replacements; line ends are
    /// kept. Returns the text and how many lines were withheld.
    pub fn text(&self, text: &str) -> (String, u32) {
        let mut out = String::with_capacity(text.len());
        let mut withheld = 0;
        for line in text.split_inclusive('\n') {
            let (body, end) = split_line_end(line);
            if looks_like_credential(body) {
                out.push_str(WITHHELD_LINE);
                withheld += 1;
            } else {
                out.push_str(&self.replace(body));
            }
            out.push_str(end);
        }
        (out, withheld)
    }

    /// A JSON document from any source, redacted recursively and key-aware; nothing is exempt.
    /// Returns how many values (or whole objects) were withheld. The document stays valid JSON.
    pub fn json(&self, value: &mut Value) -> u32 {
        self.json_at(value, "", &|_: &str| false)
    }

    /// A JSON document af itself produced: the positions `exempt` names (JSON pointers, `*`
    /// matching any member or index) are typed fields and skip the heuristic when their value
    /// is exactly a kernel identity ([`is_kernel_identity`]), a canonical decimal, a number or
    /// a boolean; every other position, and every other value in those positions, is redacted
    /// as [`Self::json`] does.
    pub fn kernel_json(&self, value: &mut Value, exempt: &[&str]) -> u32 {
        self.json_at(value, "", &|pointer: &str| {
            exempt
                .iter()
                .any(|pattern| pointer_matches(pattern, pointer))
        })
    }

    /// A JSON document af itself produced whose identity positions follow a rule rather than a
    /// list: `exempt` judges each JSON pointer, and a value there skips the heuristic only when
    /// it is exactly a kernel identity, a canonical decimal, a number or a boolean, as in
    /// [`Self::kernel_json`].
    pub fn kernel_json_where(&self, value: &mut Value, exempt: &dyn Fn(&str) -> bool) -> u32 {
        self.json_at(value, "", exempt)
    }

    fn json_at(&self, value: &mut Value, pointer: &str, exempt: &dyn Fn(&str) -> bool) -> u32 {
        if exempt(pointer) && typed_value(value) {
            return 0;
        }
        match value {
            Value::Object(map) => {
                if map.keys().any(|name| name_is_credential(name)) {
                    *value = Value::String(WITHHELD.to_string());
                    return 1;
                }
                let mut withheld = 0;
                for (name, member) in map.iter_mut() {
                    let child = format!("{pointer}/{}", escape_pointer(name));
                    if secret_name(name) && !member.is_null() {
                        if exempt(&child) && typed_value(member) {
                            continue;
                        }
                        *member = Value::String(WITHHELD.to_string());
                        withheld += 1;
                    } else {
                        withheld += self.json_at(member, &child, exempt);
                    }
                }
                withheld
            }
            Value::Array(items) => items
                .iter_mut()
                .enumerate()
                .map(|(index, item)| self.json_at(item, &format!("{pointer}/{index}"), exempt))
                .sum(),
            Value::String(text) => {
                let (redacted, withheld) = self.value(text);
                *text = redacted;
                u32::from(withheld)
            }
            Value::Number(number) => {
                if looks_like_credential(&number.to_string()) {
                    *value = Value::String(WITHHELD.to_string());
                    1
                } else {
                    0
                }
            }
            Value::Bool(_) | Value::Null => 0,
        }
    }
}

/// `path` as JSON writes it inside a string, without the quotes.
fn json_escaped(path: &str) -> String {
    let quoted = serde_json::to_string(path).expect("a string serializes");
    quoted[1..quoted.len() - 1].to_string()
}

/// `path` with every byte outside the unreserved set (`A-Z a-z 0-9 - . _ ~`) percent-encoded,
/// in upper- or lower-case hex.
fn percent_encoded(path: &str, lower: bool) -> String {
    path.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                char::from(byte).to_string()
            } else if lower {
                format!("%{byte:02x}")
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

/// An absolute path with `.` segments and repeated separators removed and each `..` taking its
/// parent away, as the kernel would resolve it lexically.
fn normalize_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    format!("/{}", parts.join("/"))
}

/// A line's body and its terminator (`\n` or `\r\n`, or nothing at the end of the text).
fn split_line_end(line: &str) -> (&str, &str) {
    if let Some(body) = line.strip_suffix("\r\n") {
        (body, &line[body.len()..])
    } else if let Some(body) = line.strip_suffix('\n') {
        (body, &line[body.len()..])
    } else {
        (line, "")
    }
}

/// A value that validates as one of the typed kinds: a kernel identity, a canonical decimal
/// string, a number or a boolean.
fn typed_value(value: &Value) -> bool {
    match value {
        Value::String(text) => is_kernel_identity(text) || is_canonical_decimal(text),
        Value::Number(_) | Value::Bool(_) | Value::Null => true,
        Value::Array(_) | Value::Object(_) => false,
    }
}

/// The identity positions of the Worker request the kernel composes (`af.worker-request/1`):
/// each input and feedback value's `artifact_id` and `snapshot_id`, which the request's schema
/// types as digests, and inside its `payload` only the positions the schema of an artifact type
/// af owns declares as identities ([`KERNEL_PAYLOAD_IDENTITIES`]). Every other payload — the
/// Task's requirements (`af/Requirements@1`, its `specification` included), another Worker's
/// output, any type the table does not name — is untrusted JSON whatever its members are named
/// or its values look like, and so are the instructions, the reply format and the output
/// schemas: all are judged whole. Read from the document itself (each value's `artifact_type`).
#[derive(Debug, Clone, Default)]
pub struct WorkerRequestPositions {
    /// Each input and feedback value's JSON pointer, with its type's declared payload positions.
    values: BTreeMap<String, &'static [&'static str]>,
}

impl WorkerRequestPositions {
    pub fn of(document: &Value) -> Self {
        let mut values = BTreeMap::new();
        let mut value = |pointer: String, value: &Value| {
            let declared = value
                .get("artifact_type")
                .and_then(Value::as_str)
                .and_then(|kind| {
                    KERNEL_PAYLOAD_IDENTITIES
                        .iter()
                        .find(|(owned, _)| *owned == kind)
                })
                .map_or(&[][..], |(_, positions)| *positions);
            values.insert(pointer, declared);
        };
        if let Some(inputs) = document.get("inputs").and_then(Value::as_object) {
            for (port, items) in inputs {
                for (index, item) in items.as_array().into_iter().flatten().enumerate() {
                    value(format!("/inputs/{}/{index}", escape_pointer(port)), item);
                }
            }
        }
        for (index, item) in document
            .get("feedback")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .enumerate()
        {
            value(format!("/feedback/{index}"), item);
        }
        Self { values }
    }

    /// Whether `pointer` is one of the request's identity positions.
    pub fn contains(&self, pointer: &str) -> bool {
        let segments: Vec<&str> = pointer.split('/').skip(1).collect();
        let prefix = match segments.first() {
            Some(&"inputs") => 3,
            Some(&"feedback") => 2,
            _ => return false,
        };
        if segments.len() <= prefix {
            return false;
        }
        let Some(declared) = self
            .values
            .get(&format!("/{}", segments[..prefix].join("/")))
        else {
            return false;
        };
        match &segments[prefix..] {
            ["artifact_id" | "snapshot_id"] => true,
            ["payload", rest @ ..] => declared.iter().any(|position| {
                let position: Vec<&str> = position.split('/').collect();
                position.len() == rest.len()
                    && position
                        .iter()
                        .zip(rest)
                        .all(|(want, have)| *want == "*" || want == have)
            }),
            _ => false,
        }
    }
}

/// The artifact types af owns that can reach a Worker request, each with the payload positions
/// its schema under `schemas/` types as identities (digests, and the retry feedback's Attempt
/// id); `*` is any member of a map or element of an array. Admission validated each payload
/// against that schema before the request was composed; a position not listed here is judged.
pub const KERNEL_PAYLOAD_IDENTITIES: [(&str, &[&str]); 12] = [
    // source-tree-v1.json
    ("af/SourceTree@1", &["snapshot_id"]),
    // task-check-receipt-v2.json (ADR-0255)
    (
        "af/TaskCheckReceipt@2",
        &[
            "plan_id",
            "snapshot_id",
            "policy_id",
            "checks/*",
            "acceptance/record_id",
        ],
    ),
    // task-acceptance-v1.json (ADR-0255): no identity position
    ("af/TaskAcceptance@1", &[]),
    // task-retry-feedback-v1.json
    (
        "af/TaskRetryFeedback@1",
        &["attempt_id", "contract_id", "compiler/proposal_id"],
    ),
    // worker-reply-reask-v1.json (ADR-0208)
    ("af/WorkerReplyReask@1", &["raw_reply_id"]),
    // report-draft-validation-v1.json (ADR-0208): no identity position
    ("af/ReportDraftValidation@1", &[]),
    // task-review-assignment-v1.json
    (
        "af/TaskReviewAssignment@1",
        &["subject_id", "prior_history_id", "findings/*/report_ids/*"],
    ),
    // task-review-subject-v3.json
    (
        "af/TaskReviewSubject@3",
        &[
            "subject_id",
            "snapshot_id",
            "prior_history_id",
            "continuation_id",
            "subject/head_snapshot_id",
            "subject/base_snapshot_id",
            "subject/change_set_id",
            "change_scope/patch/content_id",
        ],
    ),
    // review-history-v1.json
    (
        "af/ReviewHistory@1",
        &[
            "lineage_id",
            "subject_id",
            "finding_set_id",
            "demand_set_id",
            "round_report_id",
        ],
    ),
    // task-repair-context-v1.json
    (
        "af/TaskRepairContext@1",
        &[
            "claims/*/attestation/change_set_id",
            "claims/*/attestation/evidence_ids/*",
            "claims/*/attestation/expected_finding_view_id",
            "claims/*/attestation/subject_id",
            "claims/*/attestation_id",
            "claims/*/current_view_id",
            "claims/*/original_view_id",
            "continuation/claims/*",
            "continuation/current_snapshot_id",
            "continuation/current_subject_id",
            "continuation/plan_id",
            "continuation/policy_id",
            "continuation/previous_subject_id",
            "continuation/prior_history_id",
            "continuation/task_revision_id",
            "continuation_id",
            "invocation/inputs/*/artifact_ids/*",
            "invocation/inputs/*/snapshot_id",
            "invocation/plan_id",
            "previous_snapshot_id",
            "subject/base_snapshot_id",
            "subject/change_set_id",
            "subject/head_snapshot_id",
        ],
    ),
    // document-context-v1.json
    (
        "af/DocumentContext@1",
        &[
            "feedback_ids/*",
            "invocation/inputs/*/artifact_ids/*",
            "invocation/inputs/*/snapshot_id",
            "invocation/plan_id",
        ],
    ),
    // worker-notes-v1.json
    (
        "af/WorkerNotes@1",
        &["head_snapshot_id", "inspected/*/tree_entry_digest"],
    ),
];

/// The typed positions of a record of the kernel's own (a Store event payload, a context
/// manifest), by the naming its schemas follow: identities — a member named `id`, `*_id`,
/// `digest` or `*_digest`, an element of an array member named `*_ids` or `artifact_refs` — and
/// token counters, a member named `tokens` or `*_tokens`. A value there keeps only when it is
/// exactly a kernel identity, a canonical decimal or a number; any other is judged, and every
/// other position is untrusted text.
pub fn record_identity_position(pointer: &str) -> bool {
    let mut segments = pointer.rsplit('/');
    let Some(last) = segments.next() else {
        return false;
    };
    let typed_name = |name: &str| {
        name == "id"
            || name.ends_with("_id")
            || name == "digest"
            || name.ends_with("_digest")
            || name == "tokens"
            || name.ends_with("_tokens")
    };
    if typed_name(last) {
        return true;
    }
    last.parse::<usize>().is_ok()
        && segments
            .next()
            .is_some_and(|parent| parent.ends_with("_ids") || parent == "artifact_refs")
}

fn escape_pointer(name: &str) -> String {
    name.replace('~', "~0").replace('/', "~1")
}

fn pointer_matches(pattern: &str, pointer: &str) -> bool {
    let pattern: Vec<&str> = pattern.split('/').collect();
    let pointer: Vec<&str> = pointer.split('/').collect();
    pattern.len() == pointer.len()
        && pattern
            .iter()
            .zip(&pointer)
            .all(|(want, have)| *want == "*" || want == have)
}

/// Short options that take a password as their next argument (`mysql -p VALUE`).
const SECRET_SHORT_OPTIONS: [&str; 1] = ["-p"];

/// A command line's key/value pairs under the secret-name rule: the argument after an option
/// whose name matches it and carries no `=` (`--api-key VALUE`, `-token VALUE`, `--pw VALUE`),
/// or after `-p`, is that option's value and is withheld whole as [`WITHHELD`], whatever it looks
/// like. `--name=value` forms are assignments, and every other argument is a value, that the
/// value rules judge whole afterwards. Returns the arguments and how many were withheld.
pub fn withhold_option_values(argv: &[String]) -> (Vec<String>, u32) {
    let mut out = Vec::with_capacity(argv.len());
    let mut withheld = 0;
    let mut secret_option = false;
    for argument in argv {
        if secret_option {
            out.push(WITHHELD.to_string());
            withheld += 1;
            secret_option = false;
            continue;
        }
        let name = argument.trim_start_matches('-');
        secret_option = SECRET_SHORT_OPTIONS.contains(&argument.as_str())
            || (argument.starts_with('-')
                && !name.is_empty()
                && !name.contains('=')
                && secret_name(name));
        out.push(argument.clone());
    }
    (out, withheld)
}

/// [`Redactor::text`] without replacements.
pub fn redact_text(text: &str) -> (String, u32) {
    Redactor::new().text(text)
}

/// [`Redactor::json`] without replacements.
pub fn redact_json(value: &mut Value) -> u32 {
    Redactor::new().json(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Design §16 item 2: a kernel-composed Worker request keeps typed identities only in the
    /// positions its kind declares — each value's `artifact_id` and `snapshot_id`, and inside a
    /// payload only what the schema of an artifact type af owns declares; every other position
    /// is untrusted JSON judged whole: a credential under an `_id` name and a secret-named
    /// member are withheld, while a digest there is text, and a digest is no credential (the
    /// 2026-10-20 audit's rule), so it stays — as text, not as a typed identity.
    #[test]
    fn kernel_documents_keep_typed_values_only_in_declared_positions() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let hex = "0123456789abcdef".repeat(4);
        let mut request = json!({
            "instructions": format!("use {digest}"),
            "inputs": {
                "receipt": [{"artifact_id": digest, "artifact_type": "af/TaskCheckReceipt@2",
                    "snapshot_id": digest,
                    "payload": {"snapshot_id": digest, "checks": {"syntax": digest},
                                "note": digest, "plan_id": "password=violet"}}],
                "requirements": [{"artifact_id": digest, "artifact_type": "af/Requirements@1",
                    "payload": {"specification": {"api_token_id": hex, "plan_id": digest},
                                "snapshot_id": digest}}],
                "result": [{"artifact_id": digest, "artifact_type": "custom/Result@1",
                    "payload": {"subject_id": digest}}]},
            "feedback": [{"artifact_id": digest, "artifact_type": "af/TaskRetryFeedback@1",
                "payload": {"contract_id": digest, "code": "process_failure"}}],
            "output_schemas": {"result": {"artifact_id": digest}},
        });
        let positions = WorkerRequestPositions::of(&request);
        let withheld =
            Redactor::new().kernel_json_where(&mut request, &|pointer| positions.contains(pointer));
        let receipt = &request["inputs"]["receipt"][0];
        let requirements = &request["inputs"]["requirements"][0];
        for kept in [
            &receipt["artifact_id"],
            &receipt["snapshot_id"],
            &receipt["payload"]["snapshot_id"],
            &receipt["payload"]["checks"]["syntax"],
            &requirements["artifact_id"],
            &request["inputs"]["result"][0]["artifact_id"],
            &request["feedback"][0]["artifact_id"],
            &request["feedback"][0]["payload"]["contract_id"],
        ] {
            assert_eq!(kept, &json!(digest));
        }
        // A user-controlled payload is untrusted JSON whatever its members are named: a
        // credential under an `_id` name and a secret-named member are withheld.
        for gone in [
            &receipt["payload"]["plan_id"],
            &requirements["payload"]["specification"]["api_token_id"],
        ] {
            assert_eq!(gone, &json!(WITHHELD));
        }
        // A digest outside a declared position is judged as text, and a digest is no
        // credential: it stays, as text.
        for text in [
            &request["instructions"],
            &receipt["payload"]["note"],
            &requirements["payload"]["specification"]["plan_id"],
            &requirements["payload"]["snapshot_id"],
            &request["inputs"]["result"][0]["payload"]["subject_id"],
            &request["output_schemas"]["result"]["artifact_id"],
        ] {
            assert!(
                text.as_str().is_some_and(|text| text.contains(&digest)),
                "{text}"
            );
        }
        assert_eq!(withheld, 2);
        let mut record = json!({"artifact_refs": [digest], "event_id": "run-1",
            "usage": {"input_tokens": 12, "estimated_tokens": "42", "api_token": 12},
            "subject_id": "sk-proj-0123456789abcdefghijklmnop", "diagnostic": digest});
        Redactor::new().kernel_json_where(&mut record, &record_identity_position);
        assert_eq!(record["artifact_refs"][0], json!(digest));
        assert_eq!(record["event_id"], "run-1");
        assert_eq!(record["usage"]["input_tokens"], 12);
        assert_eq!(record["usage"]["estimated_tokens"], "42");
        assert_eq!(record["usage"]["api_token"], WITHHELD);
        assert_eq!(
            record["subject_id"], WITHHELD,
            "an untyped value in a typed position"
        );
        assert_eq!(
            record["diagnostic"],
            json!(digest),
            "a digest in text is no credential"
        );
    }

    #[test]
    fn option_values_under_secret_names_are_withheld() {
        let argv: Vec<String> = [
            "af",
            "--api-key",
            "violet",
            "-token",
            "t0k",
            "--model",
            "opus",
            "--password=hunter2",
            "-p",
            "hunter2",
            "--pw",
            "hunter3",
            "--auth",
        ]
        .map(str::to_string)
        .to_vec();
        let (kept, withheld) = withhold_option_values(&argv);
        assert_eq!(
            kept,
            [
                "af",
                "--api-key",
                WITHHELD,
                "-token",
                WITHHELD,
                "--model",
                "opus",
                "--password=hunter2",
                "-p",
                WITHHELD,
                "--pw",
                WITHHELD,
                "--auth"
            ]
        );
        assert_eq!(withheld, 4);
        assert!(looks_like_credential("--password=hunter2"));
    }

    #[test]
    fn typed_field_validations_accept_only_their_shape() {
        let digest = format!("sha256:{}", "ab".repeat(32));
        assert!(is_digest(&digest));
        assert!(!is_digest(&format!("sha256:{}", "AB".repeat(32))));
        assert!(!is_digest("sha256:abc"));
        assert!(is_identity(&digest));
        assert!(is_identity("af-run-1"));
        assert!(is_identity("correctness@1.2.0"));
        assert!(!is_identity(""));
        assert!(!is_identity("has space"));
        assert!(!is_identity("-leading"));
        assert!(is_canonical_decimal("0"));
        assert!(is_canonical_decimal(
            "340282366920938463463374607431768211455"
        ));
        assert!(!is_canonical_decimal(
            "340282366920938463463374607431768211456"
        ));
        assert!(!is_canonical_decimal("01"));
        assert!(!is_canonical_decimal("-1"));
        assert!(!is_canonical_decimal("1.5"));
    }

    #[test]
    fn text_is_judged_per_line_and_keeps_line_ends() {
        let (text, withheld) = redact_text("ok line\r\nAPI_KEY=hunter2\nlast");
        assert_eq!(text, format!("ok line\r\n{WITHHELD_LINE}\nlast"));
        assert_eq!(withheld, 1);
    }

    #[test]
    fn grants_and_the_home_prefix_are_replaced() {
        let redactor = Redactor::new()
            .with_home("/Users/alice")
            .with_grant("CODEX_HOME", "/private/var/af/codex-home");
        assert_eq!(
            redactor.replace("read /Users/alice/x and /private/var/af/codex-home/auth"),
            "read ~/x and <grant:CODEX_HOME>/auth"
        );
        // Another user whose name begins the same is not this home.
        assert_eq!(redactor.replace("/Users/alicette/x"), "/Users/alicette/x");
    }

    #[test]
    fn json_members_named_like_secrets_lose_their_values_whatever_they_are() {
        let mut document = json!({
            "password": "violet",
            "nested": {"api_key": 12345, "auth": {"user": "u"}},
            "plain": "words",
            "empty_token": null
        });
        let withheld = redact_json(&mut document);
        assert_eq!(
            document,
            json!({
                "password": WITHHELD,
                "nested": {"api_key": WITHHELD, "auth": WITHHELD},
                "plain": "words",
                "empty_token": null
            })
        );
        assert_eq!(withheld, 3);
    }

    #[test]
    fn kernel_json_exempts_only_the_named_positions_with_typed_values() {
        let digest = format!("sha256:{}", "cd".repeat(32));
        let mut document = json!({
            "artifact_id": digest,
            "note": digest,
            "refs": [digest, digest],
            "artifact_id_but_text": "has a space and sk-live-123"
        });
        let withheld = Redactor::new().kernel_json(
            &mut document,
            &["/artifact_id", "/refs/*", "/artifact_id_but_text"],
        );
        assert_eq!(document["artifact_id"], digest);
        assert_eq!(document["refs"], json!([digest, digest]));
        // Outside an exempt position a digest is judged as text, and a digest is no secret.
        assert_eq!(document["note"], digest);
        assert_eq!(document["artifact_id_but_text"], WITHHELD);
        assert_eq!(withheld, 1);
    }

    /// Every string an independent audit (2026-10-20, M7) found passing the heuristic untouched.
    const AUDIT_MISSED: [&str; 17] = [
        "https://alice:hunter2@git.example.com/org/repo.git",
        "postgres://app:S3cretPw@db.internal:5432/prod",
        "machine api.example.com login alice password hunter2",
        "AKIAIOSFODNN7EXAMPLE",
        "Enter code ABCD-EFGH at https://github.com/login/device",
        "Your one-time code: ABCD-EFGH",
        "sk- ant-api03-Xy7kL9mN2pQ4rS6tU8vW0xY1zA3bC5dE",
        "Ab3dEf6hIj9lMn2pQr5t Uv8xYz1BcD4fGh7jKl0n",
        "mysql -u root -phunter2",
        "--password hunter2",
        "Bearer: ya29.a0AfH6SMBxFIXTURE",
        "session eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJl+c2lnbmF0dXJl",
        "session eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2ln",
        "http://localhost:54545/callback#code=a1b2c3",
        "0123456789abcdef0123456789abcde",
        "q8z2m4k7x1c9v3b6n0p5l8j2h4g7f1d3s6a9w2e5",
        "Logged in as alice@example.com (org: Acme Corp)",
    ];

    /// The rules the audit's fix names, each shown alone.
    const RULES_ADDED: [&str; 6] = [
        "please enter the code WDJB-MJHT",
        "https://x-access-token@github.com/org/repo.git",
        "open https://example.com/login/device now",
        "db_pw: violet",
        "login passphrase violet",
        "ASIAIOSFODNN7EXAMPLE",
    ];

    /// What the same audit found caught, for the record: these stay caught.
    const AUDIT_CAUGHT: [&str; 11] = [
        "aws_secret wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        "github_pat_11ABCDEFG0123456789_abcdefghijklmnopqrstuvwxyz",
        "slack xoxb-1234-5678-abcdefFIXTURE",
        "https://example.com/callback?code=a1b2c3",
        "using bearer abcdef123",
        "Authorization: Basic dXNlcjpwYXNzd29yZA==",
        "PGPASSWORD=hunter2",
        "stripe sk_live_FIXTURE123",
        "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7VJTUt9Us8cKj",
        "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJlc2lnbmF0dXJl",
        "fetch failed for 3f9a1c0b7e6d5a4f3e2d1c0b9a8f7e6d5c4b3a2f1e0d9c8b",
    ];

    #[test]
    fn the_audit_strings_are_withheld_in_text_and_json() {
        for line in AUDIT_MISSED.iter().chain(&AUDIT_CAUGHT).chain(&RULES_ADDED) {
            assert!(looks_like_credential(line), "{line}");
            assert_eq!(bounded_cli_line(line), WITHHELD_LINE, "{line}");
            let (text, withheld) = redact_text(&format!("ok\n{line}\n"));
            assert_eq!(text, format!("ok\n{WITHHELD_LINE}\n"), "{line}");
            assert_eq!(withheld, 1, "{line}");
            // In a JSON document a value is judged whole whatever its member is named.
            let mut document = json!({"note": line, "list": [line]});
            assert_eq!(redact_json(&mut document), 2, "{line}");
            assert_eq!(
                document,
                json!({"note": WITHHELD, "list": [WITHHELD]}),
                "{line}"
            );
        }
        // The audit's JSON document: a URL with a password, and a password under a short name.
        let mut document =
            json!({"url": "https://alice:hunter2@git.example.com/x", "pw": "hunter2"});
        assert_eq!(redact_json(&mut document), 2);
        assert_eq!(document, json!({"url": WITHHELD, "pw": WITHHELD}));
    }

    /// The identities `git` and `af` print are no credentials: a SHA-256 digest (bare, as
    /// `sha256:…` or a Task run id), a git object id, and two of them side by side, in text and
    /// in JSON, outside any exempt position.
    #[test]
    fn digests_and_git_object_ids_are_not_withheld() {
        let digest = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
        let commit = "c79f03c0a1b2c3d4e5f60718293a4b5c6d7e8f90";
        assert_eq!(commit.len(), 40);
        for line in [
            format!("artifact sha256:{digest}"),
            format!("task task:sha256:{digest} accepted"),
            format!("sha256 {digest}"),
            format!("blob/{digest}/x"),
            format!("commit {commit}"),
            format!("af 0.12.0 (aarch64-apple-darwin, {commit})"),
            format!("{commit} {commit}"),
            format!("sha256:{digest} sha256:{digest}"),
            format!("/home/alice/state/af/telemetry/v1/blobs/9f/{digest}.gz"),
        ] {
            assert!(!looks_like_credential(&line), "{line}");
            assert_eq!(redact_text(&line), (line.clone(), 0), "{line}");
            let mut document = json!({ "note": line });
            assert_eq!(redact_json(&mut document), 0, "{line}");
        }
        // Any other length or case of hex stays a secret run.
        for line in [
            format!("{commit}a"),
            commit.to_uppercase(),
            digest[..63].to_string(),
            digest[..32].to_string(),
        ] {
            assert!(looks_like_credential(&line), "{line}");
        }
    }

    /// Ordinary Provider and af lines keep passing: prose about passwords and logins, a user name
    /// in an `ssh` URL, two paths, an ADR number beside `code`.
    #[test]
    fn ordinary_lines_still_pass() {
        for line in [
            "Your password is incorrect",
            "password authentication failed for user app",
            "Passwords do not match, please try again",
            "Enter your password:",
            "Not logged in. Please run /login",
            "Logged in using ChatGPT",
            "fatal: could not read from ssh://git@github.com/org/repo.git",
            "cp /Users/alice/Project12345678 /Users/alice/Project87654321",
            "see ADR-0112 for the exit code",
            "git diff -u",
            "codex-cli 0.121.0",
            "test redact::tests::the_audit_strings_are_withheld_in_text_and_json ... ok",
            "Error: Cannot find module '/usr/local/lib/node_modules/@anthropic-ai/claude-code/cli.js'",
        ] {
            assert!(!looks_like_credential(line), "{line}");
        }
    }

    /// A grant path is replaced however it is spelled: through the home prefix, JSON-escaped,
    /// percent-encoded, or through `.`, `..` and repeated separators.
    #[test]
    fn every_spelling_of_a_grant_path_is_replaced() {
        let redactor = Redactor::new()
            .with_grant("CLAUDE_CONFIG_DIR", "/Users/alice/.claude-work")
            .with_home("/Users/alice");
        for (text, replaced) in [
            (
                "read /Users/alice/.claude-work/x",
                "read <grant:CLAUDE_CONFIG_DIR>/x",
            ),
            ("read ~/.claude-work/x", "read <grant:CLAUDE_CONFIG_DIR>/x"),
            (
                "{\"dir\":\"\\/Users\\/alice\\/.claude-work\\/x\"}",
                "{\"dir\":\"<grant:CLAUDE_CONFIG_DIR>\\/x\"}",
            ),
            (
                "file=%2FUsers%2Falice%2F.claude-work%2Fx",
                "file=<grant:CLAUDE_CONFIG_DIR>%2Fx",
            ),
            (
                "file=%2fUsers%2falice%2f.claude-work",
                "file=<grant:CLAUDE_CONFIG_DIR>",
            ),
            (
                "at /Users/alice/./.claude-work",
                "at <grant:CLAUDE_CONFIG_DIR>",
            ),
            (
                "at /Users/alice//.claude-work/x and ~/./.claude-work",
                "at <grant:CLAUDE_CONFIG_DIR>/x and <grant:CLAUDE_CONFIG_DIR>",
            ),
            (
                "'/Users/bob/../alice/.claude-work/y'",
                "'<grant:CLAUDE_CONFIG_DIR>/y'",
            ),
            // Wherever the path starts: after `=`, `:`, a quote, `(` or whitespace.
            (
                "path=/Users/alice/./.claude-work",
                "path=<grant:CLAUDE_CONFIG_DIR>",
            ),
            (
                "--dir=/Users/alice//.claude-work/x",
                "--dir=<grant:CLAUDE_CONFIG_DIR>/x",
            ),
            (
                "\"/Users/alice/./.claude-work\"",
                "\"<grant:CLAUDE_CONFIG_DIR>\"",
            ),
            (
                "dir:/Users/alice/./.claude-work/x",
                "dir:<grant:CLAUDE_CONFIG_DIR>/x",
            ),
            (
                "open(/Users/alice//.claude-work)",
                "open(<grant:CLAUDE_CONFIG_DIR>)",
            ),
            (
                "at\t/Users/alice/./.claude-work/x",
                "at\t<grant:CLAUDE_CONFIG_DIR>/x",
            ),
            (
                "--dir=~/./.claude-work/x",
                "--dir=<grant:CLAUDE_CONFIG_DIR>/x",
            ),
            (
                "a/b=/Users/alice/./.claude-work",
                "a/b=<grant:CLAUDE_CONFIG_DIR>",
            ),
            (
                "PATH=/usr/bin:/Users/alice//.claude-work/bin",
                "PATH=/usr/bin:<grant:CLAUDE_CONFIG_DIR>/bin",
            ),
            // Other paths, normal or not, keep their bytes apart from the home prefix.
            ("at /Users/alice/./other", "at ~/./other"),
        ] {
            assert_eq!(redactor.replace(text), replaced, "{text}");
        }
        // A grant behind a link is also replaced by the path it resolves to.
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().canonicalize().unwrap().join("target");
        let link = directory.path().join("link");
        std::fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let redactor = Redactor::new().with_grant("CODEX_HOME", link.to_str().unwrap());
        assert_eq!(
            redactor.replace(&format!("{}/auth.json", target.display())),
            "<grant:CODEX_HOME>/auth.json"
        );
    }
}
