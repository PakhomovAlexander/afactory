use crate::lexer::{is_identifier, is_namespace};
mod control;
mod expression;

use crate::ast::*;
use crate::{Diagnostic, DiagnosticKind, Span, Token, TokenKind::*};

type Result<T> = std::result::Result<T, Diagnostic>;

pub(super) fn parse(tokens: Vec<Token<'_>>, legacy_tool_preview: bool) -> Result<Program<'_>> {
    Parser {
        tokens,
        cursor: 0,
        depth: 0,
        deferred: Vec::new(),
        tools_selected: false,
        legacy_tool_preview,
    }
    .program()
}

struct Parser<'s> {
    tokens: Vec<Token<'s>>,
    cursor: usize,
    depth: usize,
    deferred: Vec<Node<DeferredFeature>>,
    tools_selected: bool,
    legacy_tool_preview: bool,
}

#[derive(Clone, Copy)]
enum Fields {
    Inputs,
    Policy,
    Params,
    Schema,
}

impl<'s> Parser<'s> {
    fn program(mut self) -> Result<Program<'s>> {
        self.newlines();
        let start = self.start();
        self.expect_word("afl")?;
        let version = self.current();
        if version.kind != Int || version.text != "1" {
            return Err(
                self.diagnostic(DiagnosticKind::UnsupportedVersion, "expected AFL version 1")
            );
        }
        let version = self.take_name();
        let mut tool_contract = None;
        if !self.at(Eof) {
            self.separator()?;
        }
        if self.eat_word("tool_contract") {
            if !self.at(StringLiteral) || self.current().text != r#""afl.tools/1""# {
                return Err(self.diagnostic(
                    DiagnosticKind::ToolContractMismatch,
                    "expected tool_contract \"afl.tools/1\"",
                ));
            }
            tool_contract = Some(self.take_name());
            self.tools_selected = true;
            if !self.at(Eof) {
                self.separator()?;
            }
        }
        let mut declarations = Vec::new();
        while !self.at(Eof) {
            declarations.push(self.declaration()?);
            if !self.at(Eof) {
                self.separator()?;
            }
        }
        Ok(Program {
            span: Span {
                start,
                end: self.current().span.end,
            },
            version,
            tool_contract,
            declarations,
            deferred: self.deferred,
        })
    }

    fn declaration(&mut self) -> Result<Declaration<'s>> {
        let start = self.start();
        let decl = match self.current().text {
            "tool_contract" => {
                return Err(self.diagnostic(
                    DiagnosticKind::ToolContractMismatch,
                    "tool_contract must occur once, immediately after afl 1",
                ));
            }
            "tool" | "tool_list" => DeclarationKind::Tool(self.tool_declaration()?),
            "import" => {
                self.bump();
                let specifier = self.spelling(StringLiteral, "a quoted package specifier")?;
                self.expect_word("as")?;
                DeclarationKind::Import {
                    specifier,
                    alias: self.identifier()?,
                }
            }
            "defaults" => {
                self.bump();
                let package = self.package_ref()?;
                let properties = self.properties(LBrace, RBrace, false)?;
                for prop in &properties {
                    self.require_tool_contract(&prop.kind)?;
                }
                DeclarationKind::Defaults {
                    package,
                    properties,
                }
            }
            "schema" => {
                self.bump();
                let name = self.identifier()?;
                self.expect(LBrace, "'{'")?;
                let fields = self.entries(RBrace, false, |p| p.field(Fields::Schema))?;
                DeclarationKind::Schema { name, fields }
            }
            "agent" => {
                self.bump();
                DeclarationKind::Agent(self.agent(true)?)
            }
            "workflow" | "monitor" => {
                let keyword = self.bump();
                let monitor = keyword.text == "monitor";
                if monitor {
                    self.defer(keyword.span, DeferredFeature::Monitor);
                }
                let name = self.identifier()?;
                let body = self.workflow_body(monitor)?;
                if monitor {
                    DeclarationKind::Monitor { name, body }
                } else {
                    DeclarationKind::Workflow { name, body }
                }
            }
            "subflow" => {
                self.bump();
                let name = self.identifier()?;
                self.expect(LParen, "'('")?;
                let params = self.entries(RParen, false, |p| p.field(Fields::Params))?;
                self.expect(Arrow, "'->'")?;
                let result = self.ty()?;
                let body_start = self.start();
                self.open_block()?;
                let limits = if self.word("limits") {
                    let limits = self.header()?;
                    self.separator()?;
                    Some(limits)
                } else {
                    None
                };
                let body = self.block_body(body_start, control::BlockMode::Subflow)?;
                DeclarationKind::Subflow {
                    name,
                    params,
                    result,
                    limits,
                    body,
                }
            }
            _ => return Err(self.expected("a top-level declaration")),
        };
        Ok(self.node(start, decl))
    }

    fn require_tool_contract(&self, prop: &PropertyKind<'_>) -> Result<()> {
        if !(self.tools_selected || self.legacy_tool_preview && prop.name.kind == "tools")
            && (prop.name.kind == "accepts"
                || prop.name.kind == "tools"
                    && !matches!(&prop.value.kind, ExpressionKind::List(entries) if entries.is_empty()))
        {
            return Err(Diagnostic {
                kind: DiagnosticKind::ToolContractRequired,
                span: prop.name.span,
                message: "add tool_contract \"afl.tools/1\" immediately after afl 1 to use agent tool authority".into(),
            });
        }
        Ok(())
    }

    fn tool_declaration(&mut self) -> Result<ToolDeclaration<'s>> {
        if !self.tools_selected {
            return Err(self.diagnostic(
                DiagnosticKind::ToolContractRequired,
                "add tool_contract \"afl.tools/1\" immediately after afl 1",
            ));
        }
        let keyword = self.bump();
        let name = self.identifier()?;
        self.expect(Eq, "'='")?;
        if keyword.text == "tool_list" {
            self.expect(LBracket, "'['")?;
            let entries = self.entries(RBracket, false, Self::expression)?;
            Ok(ToolDeclaration::List { name, entries })
        } else {
            let operation = self.operation()?;
            let properties = self.properties(LBrace, RBrace, false)?;
            Ok(ToolDeclaration::Binding {
                name,
                operation,
                properties,
            })
        }
    }

    fn workflow_body(&mut self, monitor: bool) -> Result<WorkflowBody<'s>> {
        let start = self.start();
        self.open_block()?;
        let mut headers = Vec::new();
        while self.word("inputs") || self.word("policy") || self.word("limits") {
            headers.push(self.header()?);
            self.separator()?;
        }
        let mut statements = Vec::new();
        while !(self.at(RBrace) || !monitor && self.word("outputs")) {
            statements.push(self.statement()?);
            if !(self.at(RBrace) || !monitor && self.word("outputs")) {
                self.separator()?;
            }
        }
        let outputs = if !monitor && self.word("outputs") {
            let start = self.bump().span.start;
            let properties = self.properties(LBrace, RBrace, false)?;
            let section = self.node(start, properties);
            self.newlines();
            Some(section)
        } else {
            None
        };
        self.expect(RBrace, "'}'")?;
        Ok(WorkflowBody {
            span: self.span(start),
            headers,
            statements,
            outputs,
        })
    }

    fn header(&mut self) -> Result<Header<'s>> {
        let keyword = self.bump();
        let kind = match keyword.text {
            "limits" => HeaderKind::Limits(self.properties(LBrace, RBrace, false)?),
            "inputs" | "policy" => {
                self.expect(LBrace, "'{'")?;
                let mode = if keyword.text == "inputs" {
                    Fields::Inputs
                } else {
                    Fields::Policy
                };
                let fields = self.entries(RBrace, false, |p| p.field(mode))?;
                if keyword.text == "inputs" {
                    HeaderKind::Inputs(fields)
                } else {
                    HeaderKind::Policy(fields)
                }
            }
            _ => unreachable!("header lookahead"),
        };
        Ok(self.node(keyword.span.start, kind))
    }

    fn field(&mut self, mode: Fields) -> Result<Node<Field<'s>>> {
        let start = self.start();
        let name = self.member()?;
        self.expect(Colon, "':'")?;
        let ty = self.ty()?;
        let within = if matches!(mode, Fields::Inputs) && self.eat_word("within") {
            Some(self.path()?)
        } else {
            None
        };
        let default = if !matches!(mode, Fields::Policy | Fields::Schema) && self.eat(Eq) {
            Some(self.expression()?)
        } else {
            None
        };
        Ok(self.node(
            start,
            Field {
                name,
                ty,
                within,
                default,
            },
        ))
    }

    fn agent(&mut self, allow_template: bool) -> Result<Agent<'s>> {
        let template = allow_template && self.eat_word("template");
        let name = self.identifier()?;
        let from = if !template && self.eat_word("from") {
            Some(self.identifier()?)
        } else {
            None
        };
        let properties = self.properties(LBrace, RBrace, false)?;
        for prop in &properties {
            self.require_tool_contract(&prop.kind)?;
            if prop.kind.name.kind == "tools" && !self.legacy_tool_preview {
                return Err(Diagnostic {
                    kind: DiagnosticKind::AgentToolDeclaration,
                    span: prop.kind.name.span,
                    message: "declare an agent ceiling with accepts, and choose tools at agent.run"
                        .into(),
                });
            }
        }
        Ok(Agent {
            name,
            template,
            from,
            properties,
        })
    }

    fn package_ref(&mut self) -> Result<Node<PackageRef<'s>>> {
        let start = self.start();
        self.expect(At, "'@'")?;
        let namespace = self.member()?;
        self.expect(Slash, "'/'")?;
        let path = self.member_path()?;
        let version = self.version()?;
        Ok(self.node(
            start,
            PackageRef {
                namespace,
                path,
                version,
            },
        ))
    }

    fn operation(&mut self) -> Result<Node<OperationRef<'s>>> {
        let start = self.start();
        let path = self.path()?;
        let version = self.version()?;
        Ok(self.node(start, OperationRef { path, version }))
    }

    fn version(&mut self) -> Result<Option<Name<'s>>> {
        if self.eat(At) {
            Ok(Some(self.spelling(Int, "an integer version")?))
        } else {
            Ok(None)
        }
    }

    fn path(&mut self) -> Result<Path<'s>> {
        let root = self.root()?;
        self.path_after(root)
    }

    fn member_path(&mut self) -> Result<Path<'s>> {
        let root = self.member()?;
        self.path_after(root)
    }

    fn path_after(&mut self, root: Name<'s>) -> Result<Path<'s>> {
        let start = root.span.start;
        let mut parts = vec![root];
        while self.eat(Dot) {
            parts.push(self.member()?);
        }
        Ok(self.node(start, parts))
    }

    fn properties(
        &mut self,
        open: crate::TokenKind,
        close: crate::TokenKind,
        required: bool,
    ) -> Result<Vec<Property<'s>>> {
        self.expect(open, delimiter(open))?;
        self.entries(close, required, Self::property)
    }

    fn entries<T>(
        &mut self,
        close: crate::TokenKind,
        required: bool,
        mut entry: impl FnMut(&mut Self) -> Result<T>,
    ) -> Result<Vec<T>> {
        self.newlines();
        let mut entries = Vec::new();
        if required || !self.at(close) {
            loop {
                entries.push(entry(self)?);
                if self.at(close) {
                    break;
                }
                if !self.at(Newline) && !self.at(Comma) {
                    return Err(self.expected(&format!("',' or {}", delimiter(close))));
                }
                self.property_separator()?;
                if self.at(close) {
                    break;
                }
            }
        }
        self.expect(close, delimiter(close))?;
        Ok(entries)
    }

    fn property(&mut self) -> Result<Property<'s>> {
        self.property_with(|parser, _| parser.property_value())
    }

    fn property_with(
        &mut self,
        value: impl FnOnce(&mut Self, &Name<'s>) -> Result<Expression<'s>>,
    ) -> Result<Property<'s>> {
        let start = self.start();
        let name = if self.at(crate::TokenKind::StringLiteral) {
            self.take_name()
        } else {
            self.member()?
        };
        self.expect(Colon, "':'")?;
        let value = value(self, &name)?;
        Ok(self.node(start, PropertyKind { name, value }))
    }

    fn property_separator(&mut self) -> Result<()> {
        if self.eat(Comma) {
            self.newlines();
            Ok(())
        } else {
            self.separator()
        }
    }

    fn separator(&mut self) -> Result<()> {
        self.expect(Newline, "a newline")?;
        self.newlines();
        Ok(())
    }

    fn newlines(&mut self) {
        while self.eat(Newline) {}
    }

    fn open_block(&mut self) -> Result<()> {
        self.expect(LBrace, "'{'")?;
        self.newlines();
        Ok(())
    }

    // Recursive grammar paths use this shared limit. Repeated operators, suffixes
    // and list entries are represented as vectors and parsed without recursion.
    fn nested<T>(&mut self, parse: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        const MAX_NESTING: usize = 64;
        if self.depth == MAX_NESTING {
            return Err(self.diagnostic(
                DiagnosticKind::NestingLimit,
                "AFL syntax nesting limit exceeded",
            ));
        }
        self.depth += 1;
        let result = parse(self);
        self.depth -= 1;
        result
    }

    fn defer(&mut self, span: Span, feature: DeferredFeature) {
        self.deferred.push(Node {
            span,
            kind: feature,
        });
    }

    fn current(&self) -> Token<'s> {
        self.peek(0)
    }

    fn peek(&self, offset: usize) -> Token<'s> {
        self.tokens[(self.cursor + offset).min(self.tokens.len() - 1)]
    }

    fn bump(&mut self) -> Token<'s> {
        let token = self.current();
        debug_assert_ne!(token.kind, Eof);
        self.cursor += 1;
        token
    }

    fn start(&self) -> usize {
        self.current().span.start
    }

    fn span(&self, start: usize) -> Span {
        Span {
            start,
            end: self.tokens[self.cursor - 1].span.end,
        }
    }

    fn node<T>(&self, start: usize, kind: T) -> Node<T> {
        Node {
            span: self.span(start),
            kind,
        }
    }

    fn at(&self, kind: crate::TokenKind) -> bool {
        self.current().kind == kind
    }

    fn eat(&mut self, kind: crate::TokenKind) -> bool {
        if !self.at(kind) {
            return false;
        }
        self.bump();
        true
    }

    fn word(&self, word: &str) -> bool {
        self.current().kind.is_word() && self.current().text == word
    }

    fn eat_word(&mut self, word: &str) -> bool {
        if !self.word(word) {
            return false;
        }
        self.bump();
        true
    }

    fn expect(&mut self, kind: crate::TokenKind, description: &str) -> Result<()> {
        if self.eat(kind) {
            Ok(())
        } else {
            Err(self.expected(description))
        }
    }

    fn expect_word(&mut self, word: &str) -> Result<()> {
        if self.eat_word(word) {
            Ok(())
        } else {
            Err(self.expected(&format!("'{word}'")))
        }
    }

    fn spelling(&mut self, kind: crate::TokenKind, description: &str) -> Result<Name<'s>> {
        if self.at(kind) {
            Ok(self.take_name())
        } else {
            Err(self.expected(description))
        }
    }

    fn take_name(&mut self) -> Name<'s> {
        let Token { text, span, .. } = self.bump();
        Node { kind: text, span }
    }

    fn identifier(&mut self) -> Result<Name<'s>> {
        self.name_if(is_identifier, "an identifier")
    }

    fn root(&mut self) -> Result<Name<'s>> {
        self.name_if(
            |word| is_identifier(word) || is_namespace(word),
            "an expression or qualified name",
        )
    }

    fn member(&mut self) -> Result<Name<'s>> {
        self.name_if(is_member, "a member name")
    }

    fn name_if(
        &mut self,
        allowed: impl FnOnce(&str) -> bool,
        description: &str,
    ) -> Result<Name<'s>> {
        if self.current().kind.is_word() && allowed(self.current().text) {
            Ok(self.take_name())
        } else {
            Err(self.expected(description))
        }
    }

    fn expected(&self, description: &str) -> Diagnostic {
        let token = self.current();
        let found = match token.kind {
            Eof => "end of input".into(),
            Newline => "a newline".into(),
            _ => format!("{:?}", token.text),
        };
        self.diagnostic(
            DiagnosticKind::UnexpectedToken,
            format!("expected {description}, found {found}"),
        )
    }

    fn diagnostic(&self, kind: DiagnosticKind, message: impl Into<String>) -> Diagnostic {
        Diagnostic {
            kind,
            span: self.current().span,
            message: message.into(),
        }
    }
}

fn delimiter(kind: crate::TokenKind) -> &'static str {
    match kind {
        LBrace => "'{'",
        RBrace => "'}'",
        LParen => "'('",
        RParen => "')'",
        RBracket => "']'",
        _ => unreachable!("list delimiters"),
    }
}

fn is_member(word: &str) -> bool {
    is_identifier(word)
        || matches!(
            word,
            "step"
                | "grant"
                | "require"
                | "parallel"
                | "agent"
                | "context"
                | "state"
                | "branch"
                | "run"
                | "memory"
                | "inputs"
        )
}
