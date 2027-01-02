//! Offline AFL source verification and identity lowering.
use std::collections::BTreeMap;

use afl_lang::Span;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

mod authority;
pub mod binding;
mod catalog;
mod compiler;
mod control;
pub mod decision_archive;
mod expression;
mod grant;
pub use grant::ISSUE_GRANT_OP;
mod memory;
mod model;
mod monitor;
pub mod package;
pub mod runtime;
mod steps;
mod tool_preview;
mod tools;
pub mod trust;
pub mod value;

pub use authority::{
    INSPECT_CANDIDATE, OwnerGroups, candidate_observation_matches, distinct_signers,
};
pub use expression::valid_refined_string;
pub use model::{Compilation, Ir, Opcode, SourceMap, Trust, Type, Value};
pub use steps::{is_nfc_path, unicode_case_fold};
pub use tool_preview::legacy_tool_preview;
pub use tools::{CONTRACT as AGENT_TOOL_CONTRACT, locked_agent_tools, workspace_tool};

/// Maximum nesting depth permitted for recursive `@std/control@1.spawn_subrun@1`
/// invocations (depth tiers `0..=4`; depth `5` is always refused).
pub const MAX_SUBRUN_DEPTH: u8 = 4;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Location {
    pub(crate) file: String,
    line: usize,
    col: usize,
    byte_start: usize,
    byte_end: usize,
}

impl Location {
    fn new(file: &str, source: &str, span: Span) -> Self {
        let before = &source[..span.start];
        Self {
            file: file.into(),
            line: before.bytes().filter(|byte| *byte == b'\n').count() + 1,
            col: before.rsplit('\n').next().unwrap_or("").chars().count() + 1,
            byte_start: span.start,
            byte_end: span.end,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Diagnostics {
    schema: &'static str,
    source_digest: String,
    error_count: usize,
    warning_count: usize,
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Serialize)]
pub struct Diagnostic {
    pub code: &'static str,
    severity: &'static str,
    pub message: String,
    pub primary_span: Location,
    fixes: Vec<Fix>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    next_actions: Vec<NextAction>,
}

#[derive(Debug, Serialize)]
struct NextAction {
    cmd: [&'static str; 5],
    actor: &'static str,
}

#[derive(Debug, Serialize)]
struct Fix {
    description: String,
    applicability: &'static str,
    requires_source_digest: String,
    edits: Vec<Edit>,
}

#[derive(Debug, Serialize)]
struct Edit {
    file: String,
    byte_start: usize,
    byte_end: usize,
    replacement: String,
}

impl Diagnostics {
    pub fn single(file: &str, source: &str, code: &'static str, message: String) -> Self {
        Self {
            schema: "afl/diagnostics@1",
            source_digest: source_digest(source),
            error_count: 1,
            warning_count: 0,
            diagnostics: vec![Diagnostic {
                code,
                severity: "error",
                message,
                primary_span: Location::new(file, source, Span { start: 0, end: 0 }),
                fixes: Vec::new(),
                next_actions: Vec::new(),
            }],
        }
    }
}

pub fn source_digest(source: &str) -> String {
    digest(source.as_bytes())
}

impl std::fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let span = &self.primary_span;
        write!(
            f,
            "{}:{}:{}: {}: {}",
            span.file, span.line, span.col, self.code, self.message
        )
    }
}

#[derive(Debug)]
struct Error {
    code: &'static str,
    span: Span,
    message: String,
    edit: Option<Box<SourceFix>>,
}

#[derive(Debug)]
struct SourceFix {
    span: Span,
    description: String,
    applicability: &'static str,
    replacement: String,
}

type Result<T> = std::result::Result<T, Error>;

fn error(code: &'static str, span: Span, message: impl Into<String>) -> Error {
    Error {
        code,
        span,
        message: message.into(),
        edit: None,
    }
}

fn digest(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

/// Canonical Git object IDs in source literals and simulator values.
pub fn valid_git_sha(value: &str) -> bool {
    let Some((algorithm, hex)) = value.split_once(':') else {
        return false;
    };
    let size = match algorithm {
        "sha1" => 40,
        "sha256" => 64,
        _ => return false,
    };
    hex.len() == size
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Normalize a canonical (`sha1:`/`sha256:`) or raw lowercase hex (40/64-char)
/// Git object ID into its canonical digest spelling for signed bindings.
pub fn canonical_git_sha(value: &str) -> Option<String> {
    if valid_git_sha(value) {
        return Some(value.to_owned());
    }
    let lower_hex = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    match value.len() {
        40 if lower_hex(value) => Some(format!("sha1:{value}")),
        64 if lower_hex(value) => Some(format!("sha256:{value}")),
        _ => None,
    }
}

/// Checks the signing syntax for an Identifier input.
pub fn valid_identifier(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
}

#[cfg(test)]
#[test]
fn identifier_uses_signing_syntax() {
    for valid in ["a", "0", "_", "-", ".", "Az09_.-"] {
        assert!(valid_identifier(valid), "{valid:?}");
    }
    for invalid in ["", "two words", "é", "a/b", "a\n"] {
        assert!(!valid_identifier(invalid), "{invalid:?}");
    }
}

/// Compiler-known types for policy values without a source declaration.
pub fn policy_value_type(name: &str) -> Option<Type> {
    Some(match name {
        "allowed_repos" => Type::list(catalog::ty(catalog::REPO)),
        "trusted_issue_authors" | "allowed_recipients" => catalog::ty("[]Principal"),
        "etl_sources" => catalog::ty("[]Uri"),
        "allowed_metrics" => catalog::ty("[]Identifier"),
        "org_ns" => catalog::ty("Text"),
        _ => return None,
    })
}

/// Verify source against the embedded RC1 signatures. Group names remain symbolic.
pub fn compile(file: &str, source: &str) -> std::result::Result<Compilation, Diagnostics> {
    compile_with_owners(file, source, None)
}

/// An admission layer may supply an already authenticated, pinned owner directory.
/// This function does not load trust roots or treat caller data as authenticated.
pub fn compile_with_owners(
    file: &str,
    source: &str,
    owners: Option<&OwnerGroups>,
) -> std::result::Result<Compilation, Diagnostics> {
    compile_resolved(file, source, owners, &BTreeMap::new(), None)
}

fn compile_resolved(
    file: &str,
    source: &str,
    owners: Option<&OwnerGroups>,
    imports: &BTreeMap<String, String>,
    trust: Option<&trust::VerifiedTrust>,
) -> std::result::Result<Compilation, Diagnostics> {
    let source_digest = source_digest(source);
    let result = afl_lang::parse(source)
        .map_err(parse_error)
        .and_then(|program| {
            compiler::compile(
                &program,
                file,
                source,
                &source_digest,
                owners,
                imports,
                trust,
            )
        });
    result.map_err(|e| source_diagnostics(file, source, source_digest, e))
}

fn parse_error(e: afl_lang::Diagnostic) -> Error {
    let code = match e.kind {
        afl_lang::DiagnosticKind::MissingReviseExit => "E0305",
        afl_lang::DiagnosticKind::ToolContractRequired => "tools.contract_required",
        afl_lang::DiagnosticKind::ToolContractMismatch => "tools.contract_mismatch",
        afl_lang::DiagnosticKind::AgentToolDeclaration => "E0407",
        _ => "E0101",
    };
    error(code, e.span, e.message)
}

fn source_diagnostics(file: &str, source: &str, source_digest: String, e: Error) -> Diagnostics {
    let fixes = e
        .edit
        .into_iter()
        .map(|edit| Fix {
            description: edit.description,
            applicability: edit.applicability,
            requires_source_digest: source_digest.clone(),
            edits: vec![Edit {
                file: file.into(),
                byte_start: edit.span.start,
                byte_end: edit.span.end,
                replacement: edit.replacement,
            }],
        })
        .collect();
    Diagnostics {
        schema: "afl/diagnostics@1",
        source_digest,
        error_count: 1,
        warning_count: 0,
        diagnostics: vec![Diagnostic {
            code: e.code,
            severity: "error",
            message: e.message,
            primary_span: Location::new(file, source, e.span),
            fixes,
            next_actions: (e.code == "E0506")
                .then_some(NextAction {
                    cmd: ["af", "lang", "explain", "E0506", "--json"],
                    actor: "agent",
                })
                .into_iter()
                .collect(),
        }],
    }
}

/// Classify a bundled operation using the same catalog that verifies calls.
pub fn is_remote_mutation(id: &str) -> bool {
    bundled_operation(id).is_some_and(|op| op.remote_mutation)
}

/// Whether the bundled operation is explicitly admitted as a monitor observation.
pub fn is_monitor_watch(id: &str) -> bool {
    bundled_operation(id).is_some_and(|op| op.monitor_watch)
}

fn bundled_operation(id: &str) -> Option<catalog::Operation> {
    id.rsplit_once('.').and_then(|(package, operation)| {
        let (name, version) = operation.rsplit_once('@')?;
        catalog::operation(package, name, version)
    })
}
