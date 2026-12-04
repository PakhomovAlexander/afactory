//! Offline AFL source verification and identity lowering.
use std::collections::BTreeMap;

use afl_lang::Span;
use serde::Serialize;
use sha2::{Digest, Sha256};

mod authority;
mod catalog;
mod compiler;
mod control;
mod expression;
mod model;
pub mod package;
mod steps;

pub use authority::OwnerGroups;
pub use model::{Compilation, Ir, Opcode, SourceMap, Trust, Type, Value};

#[derive(Debug, Serialize)]
pub struct Location {
    file: String,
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
    edit: Option<(usize, String)>,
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
    compile_resolved(file, source, owners, &BTreeMap::new())
}

fn compile_resolved(
    file: &str,
    source: &str,
    owners: Option<&OwnerGroups>,
    imports: &BTreeMap<String, String>,
) -> std::result::Result<Compilation, Diagnostics> {
    let source_digest = digest(source.as_bytes());
    let result = afl_lang::parse(source)
        .map_err(|e| {
            let code = match e.kind {
                afl_lang::DiagnosticKind::MissingReviseExit => "E0305",
                _ => "E0101",
            };
            error(code, e.span, e.message)
        })
        .and_then(|program| {
            compiler::compile(&program, file, source, &source_digest, owners, imports)
        });
    result.map_err(|e| {
        let fixes = e
            .edit
            .into_iter()
            .map(|(offset, replacement)| Fix {
                description: "Specify the single offered choice as authorized".into(),
                applicability: "maybe_incorrect",
                requires_source_digest: source_digest.clone(),
                edits: vec![Edit {
                    file: file.into(),
                    byte_start: offset,
                    byte_end: offset,
                    replacement,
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
            }],
        }
    })
}
