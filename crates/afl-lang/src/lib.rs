//! Deterministic AFL 1 source parsing for verification and lowering.
//!
//! The syntax tree borrows source spellings and uses half-open byte spans.
//! Package resolution, type checking, effect admission and RC1 availability
//! checks belong to the verifier.

pub mod ast;
mod lexer;
mod parser;

use std::fmt;

pub use lexer::{Token, TokenKind, lex};

/// Half-open UTF-8 byte range in the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DiagnosticKind {
    UnexpectedCharacter,
    InvalidString,
    InvalidNumericSuffix,
    UnexpectedToken,
    UnsupportedVersion,
    MissingReviseExit,
    NestingLimit,
    ToolContractRequired,
    ToolContractMismatch,
    AgentToolDeclaration,
}

/// The first lexical or syntactic error, with its exact source range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub kind: DiagnosticKind,
    pub span: Span,
    pub message: String,
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} (bytes {}..{})",
            self.message, self.span.start, self.span.end
        )
    }
}

impl std::error::Error for Diagnostic {}

/// Parse the full AFL 1 input, including workflow bodies and deferred syntax.
pub fn parse(source: &str) -> Result<ast::Program<'_>, Diagnostic> {
    parser::parse(lex(source)?, false)
}

/// Parse earlier tool-list syntax for source comparison only.
pub fn parse_legacy_tool_preview(source: &str) -> Result<ast::Program<'_>, Diagnostic> {
    parser::parse(lex(source)?, true)
}
