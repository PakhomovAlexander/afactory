//! Offline AFL source verification and identity lowering.
use std::collections::BTreeMap;

use afl_lang::Span;
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
use serde::Serialize;
=======
use serde::{Deserialize, Serialize};
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
use sha2::{Digest, Sha256};

mod authority;
mod catalog;
mod compiler;
mod control;
mod expression;
mod model;
pub mod package;
mod steps;
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
=======
pub mod trust;
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea

pub use authority::{OwnerGroups, distinct_signers};
pub use model::{Compilation, Ir, Opcode, SourceMap, Trust, Type, Value};

<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
#[derive(Debug, Serialize)]
pub struct Location {
    file: String,
=======
#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Location {
    pub(crate) file: String,
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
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
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
    compile_resolved(file, source, owners, &BTreeMap::new())
=======
    compile_resolved(file, source, owners, &BTreeMap::new(), None)
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
}

fn compile_resolved(
    file: &str,
    source: &str,
    owners: Option<&OwnerGroups>,
    imports: &BTreeMap<String, String>,
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
=======
    trust: Option<&trust::VerifiedTrust>,
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
) -> std::result::Result<Compilation, Diagnostics> {
    let source_digest = source_digest(source);
    let result = afl_lang::parse(source)
        .map_err(|e| {
            let code = match e.kind {
                afl_lang::DiagnosticKind::MissingReviseExit => "E0305",
                _ => "E0101",
            };
            error(code, e.span, e.message)
        })
        .and_then(|program| {
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
            compiler::compile(&program, file, source, &source_digest, owners, imports)
=======
            compiler::compile(
                &program,
                file,
                source,
                &source_digest,
                owners,
                imports,
                trust,
            )
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
        });
    result.map_err(|e| {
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
    })
}

/// Classify a bundled operation using the same catalog that verifies calls.
pub fn is_remote_mutation(id: &str) -> bool {
    id.rsplit_once('.')
        .and_then(|(package, operation)| {
            let (name, version) = operation.rsplit_once('@')?;
            catalog::operation(package, name, version)
        })
        .is_some_and(|op| op.remote_mutation)
}
