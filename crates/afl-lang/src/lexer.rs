use crate::{Diagnostic, DiagnosticKind, Span};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    /// An identifier or a contextual word without a structural keyword spelling.
    Word,
    /// A structural keyword or namespace. Some can also serve as member names.
    Keyword,
    StringLiteral,
    Int,
    Duration,
    Size,
    Bool,
    NoneLiteral,
    Newline,
    LBrace,
    RBrace,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    EqEq,
    Bang,
    Ne,
    Dot,
    Range,
    Colon,
    Comma,
    At,
    Pipe,
    Or,
    And,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Arrow,
    FatArrow,
    Eof,
}

impl TokenKind {
    pub(crate) fn is_word(self) -> bool {
        matches!(self, Self::Word | Self::Keyword)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token<'s> {
    pub kind: TokenKind,
    pub text: &'s str,
    pub span: Span,
}

/// Tokenize AFL 1 source, preserving newlines and omitting comments and spaces.
/// The final token is EOF with an empty span at the end of the source.
pub fn lex(source: &str) -> Result<Vec<Token<'_>>, Diagnostic> {
    use TokenKind::*;

    let mut tokens = Vec::new();
    let mut pos = 0;
    while pos < source.len() {
        let start = pos;
        let tail = &source[start..];
        let kind = match tail.as_bytes() {
            [b' ' | b'\t', ..] => {
                pos += 1;
                continue;
            }
            [b'/', b'/', ..] => {
                pos += tail.find(['\r', '\n']).unwrap_or(tail.len());
                continue;
            }
            [b'\r', b'\n', ..] => {
                pos += 2;
                Newline
            }
            [b'\n', ..] => {
                pos += 1;
                Newline
            }
            [b'"', ..] => {
                pos += string_len(tail, start)?;
                StringLiteral
            }
            [b'0'..=b'9', ..] => {
                let digits = tail.bytes().take_while(u8::is_ascii_digit).count();
                let suffix = tail[digits..].bytes().take_while(|b| word_byte(*b)).count();
                pos += digits + suffix;
                match &source[start + digits..pos] {
                    "" => Int,
                    "ms" | "s" | "m" | "h" | "d" => Duration,
                    "B" | "KiB" | "MiB" | "GiB" | "TiB" => Size,
                    invalid => {
                        return Err(Diagnostic {
                            kind: DiagnosticKind::InvalidNumericSuffix,
                            span: Span {
                                start: start + digits,
                                end: pos,
                            },
                            message: format!("invalid numeric suffix {invalid:?}"),
                        });
                    }
                }
            }
            [b'a'..=b'z' | b'A'..=b'Z' | b'_', ..] => {
                pos += tail.bytes().take_while(|b| word_byte(*b)).count();
                match &source[start..pos] {
                    "true" | "false" => Bool,
                    "none" => NoneLiteral,
                    word if is_identifier(word) => Word,
                    _ => Keyword,
                }
            }
            bytes => {
                let (kind, len) = match bytes {
                    [b'<', b'=', ..] => (Le, 2),
                    [b'>', b'=', ..] => (Ge, 2),
                    [b'=', b'=', ..] => (EqEq, 2),
                    [b'!', b'=', ..] => (Ne, 2),
                    [b'.', b'.', ..] => (Range, 2),
                    [b'|', b'|', ..] => (Or, 2),
                    [b'&', b'&', ..] => (And, 2),
                    [b'-', b'>', ..] => (Arrow, 2),
                    [b'=', b'>', ..] => (FatArrow, 2),
                    [b'{', ..] => (LBrace, 1),
                    [b'}', ..] => (RBrace, 1),
                    [b'(', ..] => (LParen, 1),
                    [b')', ..] => (RParen, 1),
                    [b'[', ..] => (LBracket, 1),
                    [b']', ..] => (RBracket, 1),
                    [b'<', ..] => (Lt, 1),
                    [b'>', ..] => (Gt, 1),
                    [b'=', ..] => (Eq, 1),
                    [b'!', ..] => (Bang, 1),
                    [b'.', ..] => (Dot, 1),
                    [b':', ..] => (Colon, 1),
                    [b',', ..] => (Comma, 1),
                    [b'@', ..] => (At, 1),
                    [b'|', ..] => (Pipe, 1),
                    [b'+', ..] => (Plus, 1),
                    [b'-', ..] => (Minus, 1),
                    [b'*', ..] => (Star, 1),
                    [b'/', ..] => (Slash, 1),
                    [b'%', ..] => (Percent, 1),
                    _ => {
                        let ch = tail.chars().next().expect("nonempty tail");
                        return Err(Diagnostic {
                            kind: DiagnosticKind::UnexpectedCharacter,
                            span: Span {
                                start,
                                end: start + ch.len_utf8(),
                            },
                            message: format!("unexpected character {ch:?}"),
                        });
                    }
                };
                pos += len;
                kind
            }
        };
        tokens.push(Token {
            kind,
            text: &source[start..pos],
            span: Span { start, end: pos },
        });
    }
    tokens.push(Token {
        kind: Eof,
        text: "",
        span: Span {
            start: pos,
            end: pos,
        },
    });
    Ok(tokens)
}

fn word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn string_len(tail: &str, start: usize) -> Result<usize, Diagnostic> {
    let error = |pos, len, message: &str| Diagnostic {
        kind: DiagnosticKind::InvalidString,
        span: Span {
            start: start + pos,
            end: start + pos + len,
        },
        message: message.into(),
    };
    let mut chars = tail.char_indices();
    chars.next();
    while let Some((pos, ch)) = chars.next() {
        match ch {
            '"' => return Ok(pos + 1),
            '\r' | '\n' => return Err(error(pos, 1, "newline in string literal")),
            '\\' => match chars.next() {
                Some((_, '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't')) => {}
                Some((_, 'u')) => {
                    for _ in 0..4 {
                        match chars.next() {
                            Some((_, ch)) if ch.is_ascii_hexdigit() => {}
                            Some((pos, ch)) => {
                                return Err(error(
                                    pos,
                                    ch.len_utf8(),
                                    "expected a hex digit in Unicode escape",
                                ));
                            }
                            None => return Err(error(tail.len(), 0, "incomplete Unicode escape")),
                        }
                    }
                }
                Some((pos, ch)) => return Err(error(pos, ch.len_utf8(), "invalid string escape")),
                None => return Err(error(tail.len(), 0, "incomplete string escape")),
            },
            _ => {}
        }
    }
    Err(error(0, tail.len(), "unterminated string literal"))
}

pub(crate) fn is_namespace(word: &str) -> bool {
    matches!(
        word,
        "in" | "out" | "policy" | "run" | "env" | "state" | "ev"
    )
}

pub(crate) fn is_identifier(word: &str) -> bool {
    !is_namespace(word)
        && !matches!(
            word,
            "afl"
                | "import"
                | "as"
                | "defaults"
                | "agent"
                | "template"
                | "from"
                | "workflow"
                | "monitor"
                | "subflow"
                | "inputs"
                | "outputs"
                | "limits"
                | "within"
                | "memory"
                | "context"
                | "let"
                | "step"
                | "require"
                | "else"
                | "cancel"
                | "escalate"
                | "hook"
                | "cleanup"
                | "obligation"
                | "branch"
                | "match"
                | "when"
                | "emit"
                | "call"
                | "with"
                | "approval"
                | "decide"
                | "grant"
                | "parallel"
                | "optional"
                | "revise"
                | "continue"
                | "break"
                | "abort"
                | "on_event"
                | "for_batch"
                | "for_each"
                | "for"
                | "yield"
                | "acc"
                | "is"
                | "of"
                | "all"
        )
}
