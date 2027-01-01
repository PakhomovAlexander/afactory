use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BlockMode {
    Void,
    Statement,
    Pure,
    Subflow,
    Revise,
    ReviseArm,
    ItemLoop,
    SequentialLoop,
}

impl BlockMode {
    fn accepts_revise_exit(self) -> bool {
        matches!(self, Self::Revise | Self::ReviseArm)
    }

    fn accepts_emit(self) -> bool {
        matches!(
            self,
            Self::Statement | Self::Pure | Self::Subflow | Self::ReviseArm | Self::SequentialLoop
        )
    }
}

impl<'s> Parser<'s> {
    pub(super) fn statement(&mut self) -> Result<Statement<'s>> {
        self.nested(Self::statement_kind)
    }

    fn statement_kind(&mut self) -> Result<Statement<'s>> {
        let start = self.start();
        if self.word("branch") || self.word("match") {
            let dispatch = self.dispatch(BlockMode::Statement)?;
            return Ok(self.node(start, StatementKind::Dispatch(dispatch)));
        }
        let keyword = self.current();
        let kind = match keyword.text {
            "let" => {
                self.bump();
                let name = self.identifier()?;
                let ty = self.eat(Colon).then(|| self.ty()).transpose()?;
                self.expect(Eq, "'='")?;
                StatementKind::Let {
                    name,
                    ty,
                    value: self.expression()?,
                }
            }
            "step" => {
                self.bump();
                let name = self.identifier()?;
                self.expect(Eq, "'='")?;
                StatementKind::Step {
                    name,
                    step: self.step()?,
                }
            }
            "require" => {
                self.bump();
                let condition = self.expression()?;
                self.expect_word("else")?;
                StatementKind::Require {
                    condition,
                    failure: self.failure()?,
                }
            }
            "escalate" => {
                self.bump();
                StatementKind::Escalate(self.parenthesized_expression()?)
            }
            "memory" => {
                self.bump();
                let name = self.identifier()?;
                self.expect(Colon, "':'")?;
                let ty = self.ty()?;
                StatementKind::Memory {
                    name,
                    ty,
                    properties: self.properties(LBrace, RBrace, false)?,
                }
            }
            "context" => {
                self.bump();
                let name = self.identifier()?;
                StatementKind::Context {
                    name,
                    properties: self.properties(LBrace, RBrace, false)?,
                }
            }
            "tool" | "tool_list" => StatementKind::Tool(self.tool_declaration()?),
            "agent" => {
                self.bump();
                StatementKind::Agent(self.agent(false)?)
            }
            "hook" => {
                self.bump();
                self.hook()?
            }
            "cleanup" => {
                self.bump();
                let properties = self.properties(LParen, RParen, true)?;
                StatementKind::Cleanup {
                    properties,
                    body: self.block(BlockMode::Void)?,
                }
            }
            "obligation" => {
                self.bump();
                let name = self.identifier()?;
                let properties = self.properties(LParen, RParen, true)?;
                StatementKind::Obligation {
                    name,
                    properties,
                    body: self.block(BlockMode::Void)?,
                }
            }
            "monitor" => {
                self.bump();
                StatementKind::Monitor(self.monitor()?)
            }
            _ => return Err(self.expected("a statement")),
        };
        Ok(self.node(start, kind))
    }

    fn hook(&mut self) -> Result<StatementKind<'s>> {
        let name = self.identifier()?;
        match self.current().text {
            "on_step_start"
            | "on_step_complete"
            | "on_error"
            | "on_budget_threshold"
            | "on_decision_requested"
            | "on_exhaust"
            | "on_drain"
            | "on_timeout" => {}
            _ => return Err(self.expected("a hook event")),
        }
        let event = self.take_name();
        self.expect(LParen, "'('")?;
        self.newlines();
        let filter = if self.eat(RParen) {
            None
        } else if self.property_ahead() {
            Some(HookFilter::Properties(self.entries(
                RParen,
                true,
                Self::property,
            )?))
        } else {
            let expression = self.expression()?;
            self.newlines();
            self.expect(RParen, "')'")?;
            Some(HookFilter::Expression(expression))
        };
        self.expect_word("for")?;
        let workflow = self.identifier()?;
        let body = self.block(BlockMode::Void)?;
        Ok(StatementKind::Hook {
            name,
            event,
            filter,
            workflow,
            body,
        })
    }

    fn monitor(&mut self) -> Result<Monitor<'s>> {
        let name = self.identifier()?;
        self.open_block()?;
        let mut properties = Vec::new();
        while self.property_ahead() {
            properties.push(self.property()?);
            let comma = self.eat(Comma);
            if self.at(Newline) {
                self.newlines();
            } else if !(comma && self.property_ahead() || self.at(RBrace)) {
                return Err(self.expected("a newline after monitor properties"));
            }
        }
        let grant = if self.word("grant") {
            let keyword = self.bump();
            let name = self.identifier()?;
            let properties = self.properties(LBrace, RBrace, false)?;
            let grant = self.node(keyword.span.start, NamedProperties { name, properties });
            self.separator()?;
            Some(grant)
        } else {
            None
        };
        let handler = if self.word("on_event") {
            let start = self.bump().span.start;
            self.expect(LParen, "'('")?;
            let event = if self.word("ev") {
                self.take_name()
            } else {
                self.identifier()?
            };
            self.expect(RParen, "')'")?;
            let body = self.block(BlockMode::Void)?;
            let handler = self.node(start, MonitorHandler { event, body });
            self.newlines();
            Some(handler)
        } else {
            None
        };
        self.expect(RBrace, "'}'")?;
        Ok(Monitor {
            name,
            properties,
            grant,
            handler,
        })
    }

    fn step(&mut self) -> Result<Step<'s>> {
        self.nested(Self::step_kind)
    }

    fn step_kind(&mut self) -> Result<Step<'s>> {
        let start = self.start();
        if self.word("branch") || self.word("match") {
            let dispatch = self.dispatch(BlockMode::Statement)?;
            return Ok(self.node(start, StepKind::Dispatch(dispatch)));
        }
        let keyword = self.current();
        let kind = match keyword.text {
            "call" => {
                self.bump();
                let target = self.operation()?;
                let args = self.arguments(false)?;
                if target
                    .kind
                    .path
                    .kind
                    .last()
                    .is_some_and(|name| name.kind == "run")
                {
                    for arg in &args {
                        if let ArgumentKind::Named(prop) = &arg.kind {
                            self.require_tool_contract(prop)?;
                        }
                    }
                }
                let approval = if self.word("with") {
                    let start = self.bump().span.start;
                    self.expect_word("approval")?;
                    let args = self.arguments(true)?;
                    Some(self.node(start, args))
                } else {
                    None
                };
                StepKind::Call {
                    target,
                    args,
                    approval,
                }
            }
            "agent" => {
                self.bump();
                self.expect(Dot, "'.'")?;
                self.expect_word("run")?;
                let args = self.arguments(false)?;
                for arg in &args {
                    if let ArgumentKind::Named(prop) = &arg.kind {
                        self.require_tool_contract(prop)?;
                    }
                }
                StepKind::Run(args)
            }
            "decide" => {
                self.bump();
                StepKind::Decide(self.properties(LParen, RParen, true)?)
            }
            "grant" => {
                self.bump();
                let args = self.arguments(true)?;
                StepKind::Grant {
                    args,
                    properties: self.properties(LBrace, RBrace, false)?,
                }
            }
            "parallel" => {
                self.bump();
                self.parallel()?
            }
            "revise" => {
                self.bump();
                self.expect(LParen, "'('")?;
                let properties = self.entries(RParen, true, |parser| {
                    parser.property_with(|parser, name| {
                        if name.kind == "on_exhaust"
                            && matches!(parser.current().text, "cancel" | "escalate")
                            && matches!(parser.peek(1).kind, RParen | Comma | Newline)
                        {
                            let action = parser.take_name();
                            return Ok(Node {
                                span: action.span,
                                kind: ExpressionKind::Name(action),
                            });
                        }
                        parser.property_value()
                    })
                })?;
                self.expect_word("state")?;
                let body = self.block(BlockMode::Revise)?;
                StepKind::Revise { properties, body }
            }
            "for_batch" | "for_each" => {
                self.bump();
                if keyword.text == "for_batch" {
                    self.defer(keyword.span, DeferredFeature::ForBatch);
                    StepKind::ForBatch(self.item_loop()?)
                } else {
                    StepKind::ForEach(self.item_loop()?)
                }
            }
            "for" => {
                self.bump();
                self.sequential_loop()?
            }
            _ => return Err(self.expected("a step expression")),
        };
        Ok(self.node(start, kind))
    }

    fn parallel(&mut self) -> Result<StepKind<'s>> {
        let properties = if self.at(LParen) {
            self.properties(LParen, RParen, true)?
        } else {
            Vec::new()
        };
        self.open_block()?;
        let mut arms = Vec::new();
        while !self.at(RBrace) {
            let start = self.start();
            let name = self.identifier()?;
            self.expect(Colon, "':'")?;
            let optional = if self.word("optional") {
                let start = self.bump().span.start;
                let properties = self.properties(LParen, RParen, true)?;
                Some(self.node(start, properties))
            } else {
                None
            };
            let step = self.step()?;
            arms.push(self.node(
                start,
                ParallelArm {
                    name,
                    optional,
                    step,
                },
            ));
            if !self.at(RBrace) {
                self.separator()?;
            }
        }
        self.expect(RBrace, "'}'")?;
        Ok(StepKind::Parallel { properties, arms })
    }

    fn item_loop(&mut self) -> Result<ItemLoop<'s>> {
        let item = self.identifier()?;
        self.expect_word("in")?;
        let source = self.path()?;
        self.expect_word("with")?;
        let properties = self.properties(LParen, RParen, true)?;
        let body = self.block(BlockMode::ItemLoop)?;
        Ok(ItemLoop {
            item,
            source,
            properties,
            body,
        })
    }

    fn sequential_loop(&mut self) -> Result<StepKind<'s>> {
        let item = self.identifier()?;
        self.expect_word("in")?;
        let source = self.path()?;
        self.expect_word("acc")?;
        let start = self.start();
        let name = self.identifier()?;
        self.expect(Colon, "':'")?;
        let ty = self.ty()?;
        self.expect(Eq, "'='")?;
        let initial = self.expression()?;
        let accumulator = Box::new(self.node(start, Accumulator { name, ty, initial }));
        self.expect_word("with")?;
        let properties = self.properties(LParen, RParen, true)?;
        let body = self.block(BlockMode::SequentialLoop)?;
        Ok(StepKind::For {
            item,
            source,
            accumulator,
            properties,
            body,
        })
    }

    pub(super) fn dispatch(&mut self, mode: BlockMode) -> Result<Dispatch<'s>> {
        self.nested(|p| p.dispatch_inner(mode))
    }

    fn dispatch_inner(&mut self, mode: BlockMode) -> Result<Dispatch<'s>> {
        let kind = if self.eat_word("branch") {
            DispatchKind::Branch
        } else {
            self.expect_word("match")?;
            DispatchKind::Match
        };
        let subject = Box::new(self.expression()?);
        self.open_block()?;
        let mut arms = Vec::new();
        loop {
            let start = self.start();
            let guard = if kind == DispatchKind::Branch && self.eat_word("when") {
                Guard::When(self.expression()?)
            } else {
                Guard::Pattern(self.pattern()?)
            };
            self.expect(FatArrow, "'=>'")?;
            let body = self.block(mode)?;
            arms.push(self.node(start, Arm { guard, body }));
            if kind == DispatchKind::Match {
                self.eat(Comma);
            }
            self.newlines();
            if self.at(RBrace) || kind == DispatchKind::Branch && self.word("else") {
                break;
            }
        }
        let fallback =
            if kind == DispatchKind::Branch && (mode == BlockMode::Pure || self.word("else")) {
                self.expect_word("else")?;
                self.expect(FatArrow, "'=>'")?;
                let body = self.block(mode)?;
                self.newlines();
                Some(Box::new(body))
            } else {
                None
            };
        self.expect(RBrace, "'}'")?;
        Ok(Dispatch {
            kind,
            subject,
            arms,
            fallback,
        })
    }

    fn pattern(&mut self) -> Result<Pattern<'s>> {
        self.nested(|p| {
            let first = p.pattern_alt()?;
            if !p.eat(Pipe) {
                return Ok(first);
            }
            let start = first.span.start;
            let mut alternatives = vec![first];
            loop {
                alternatives.push(p.pattern_alt()?);
                if !p.eat(Pipe) {
                    return Ok(p.node(start, PatternKind::Alternatives(alternatives)));
                }
            }
        })
    }

    fn pattern_alt(&mut self) -> Result<Pattern<'s>> {
        let start = self.start();
        let kind = if self.eat_word("_") {
            PatternKind::Wildcard
        } else if let Some(literal) = self.literal() {
            PatternKind::Literal(literal)
        } else {
            let name = self.identifier()?;
            if !self.eat(LParen) {
                PatternKind::Binding(name)
            } else if name.kind == "some" {
                let name = self.identifier()?;
                self.expect(RParen, "')'")?;
                PatternKind::Some(name)
            } else {
                let mut fields = Vec::new();
                while !self.at(RParen) {
                    fields.push(self.pattern()?);
                    if !self.eat(Comma) {
                        break;
                    }
                }
                self.expect(RParen, "')'")?;
                PatternKind::Constructor { name, fields }
            }
        };
        Ok(self.node(start, kind))
    }

    fn block(&mut self, mode: BlockMode) -> Result<Block<'s>> {
        let start = self.start();
        self.open_block()?;
        self.block_body(start, mode)
    }

    pub(super) fn block_body(&mut self, start: usize, mode: BlockMode) -> Result<Block<'s>> {
        let mut statements = Vec::new();
        let exit = loop {
            let start = self.start();
            let terminal = if self.at(RBrace) {
                match mode {
                    BlockMode::Revise => {
                        return Err(self.diagnostic(
                            DiagnosticKind::MissingReviseExit,
                            "revise requires a terminal exit",
                        ));
                    }
                    BlockMode::Pure | BlockMode::SequentialLoop => {
                        return Err(self.expected("'emit'"));
                    }
                    _ => break None,
                }
            } else if mode.accepts_emit() && self.eat_word("emit") {
                Exit::Emit(self.expression()?)
            } else if mode == BlockMode::ItemLoop && self.eat_word("yield") {
                Exit::Yield(self.expression()?)
            } else if mode.accepts_revise_exit()
                && (self.word("break") || self.word("continue") || self.word("abort"))
            {
                self.revise_terminal()?
            } else if mode.accepts_revise_exit() && (self.word("branch") || self.word("match")) {
                let dispatch = self.dispatch(BlockMode::ReviseArm)?;
                if self.is_revise_dispatch(&dispatch)? {
                    Exit::ReviseDispatch(dispatch)
                } else {
                    statements.push(self.node(start, StatementKind::Dispatch(dispatch)));
                    self.after_statement(mode)?;
                    continue;
                }
            } else {
                if mode == BlockMode::Pure && !self.word("let") {
                    return Err(self.expected("'let' or 'emit' in a pure block"));
                }
                statements.push(self.statement()?);
                self.after_statement(mode)?;
                continue;
            };
            let exit = self.node(start, terminal);
            self.newlines();
            break Some(Box::new(exit));
        };
        self.expect(RBrace, "'}'")?;
        Ok(self.node(start, BlockBody { statements, exit }))
    }

    fn after_statement(&mut self, mode: BlockMode) -> Result<()> {
        match mode {
            BlockMode::Pure
            | BlockMode::Revise
            | BlockMode::ItemLoop
            | BlockMode::SequentialLoop => self.separator(),
            BlockMode::Subflow if self.word("emit") => Ok(()),
            _ if self.at(RBrace) => Ok(()),
            _ => self.separator(),
        }
    }

    fn revise_terminal(&mut self) -> Result<Exit<'s>> {
        let terminal = self.bump();
        if terminal.text == "abort" {
            return Ok(Exit::Abort(self.parenthesized_expression()?));
        }
        let state = self.properties(LBrace, RBrace, false)?;
        if terminal.text == "break" {
            Ok(Exit::Break(state))
        } else {
            Ok(Exit::Continue(state))
        }
    }

    // A branch in a revise body can be an ordinary statement or the terminal
    // dispatch. Parse its arms once and decide from their explicit exits.
    fn is_revise_dispatch(&self, dispatch: &Dispatch<'s>) -> Result<bool> {
        let has_exit = |body: &Block<'s>| {
            matches!(
                body.kind.exit.as_deref().map(|exit| &exit.kind),
                Some(Exit::Break(_) | Exit::Continue(_) | Exit::Abort(_) | Exit::ReviseDispatch(_))
            )
        };
        let any_exit = dispatch.arms.iter().any(|arm| has_exit(&arm.kind.body))
            || dispatch.fallback.as_deref().is_some_and(has_exit);
        if !any_exit {
            return Ok(false);
        }
        for arm in &dispatch.arms {
            if !matches!(arm.kind.guard, Guard::Pattern(_)) || !has_exit(&arm.kind.body) {
                return Err(Diagnostic {
                    kind: DiagnosticKind::MissingReviseExit,
                    span: arm.span,
                    message: "revise dispatch requires a pattern and terminal exit in each arm"
                        .into(),
                });
            }
        }
        if dispatch.kind == DispatchKind::Branch
            && !dispatch.fallback.as_deref().is_some_and(has_exit)
        {
            return Err(self.diagnostic(
                DiagnosticKind::MissingReviseExit,
                "revise branch requires an else arm with a terminal exit",
            ));
        }
        Ok(true)
    }
}
