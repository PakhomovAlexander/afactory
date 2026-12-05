use super::control::BlockMode;
use super::*;

impl<'s> Parser<'s> {
    pub(super) fn ty(&mut self) -> Result<Type<'s>> {
        self.nested(Self::union_type)
    }

    fn union_type(&mut self) -> Result<Type<'s>> {
        let first = self.postfix_type()?;
        if !self.eat(Pipe) {
            return Ok(first);
        }
        let start = first.span.start;
        let mut types = vec![first];
        loop {
            types.push(self.postfix_type()?);
            if !self.eat(Pipe) {
                return Ok(self.node(start, TypeKind::Union(types)));
            }
        }
    }

    fn postfix_type(&mut self) -> Result<Type<'s>> {
        let start = self.start();
        let kind = if self.eat(LParen) {
            self.newlines();
            let first = self.ty()?;
            self.expect(Comma, "',' in a tuple type")?;
            TypeKind::Tuple(self.tuple_tail(first, Self::ty)?)
        } else {
            let path = self.path()?;
            let mut args = Vec::new();
            if self.eat(Lt) {
                loop {
                    args.push(self.type_arg()?);
                    if !self.eat(Comma) {
                        break;
                    }
                }
                self.expect(Gt, "'>'")?;
            }
            TypeKind::Named { path, args }
        };
        Ok(self.node(start, kind))
    }

    fn type_arg(&mut self) -> Result<Node<TypeArgument<'s>>> {
        let start = self.start();
        let kind = if self.at(StringLiteral) {
            TypeArgument::String(self.take_name())
        } else if self.at(At) {
            TypeArgument::Package(self.package_ref()?.kind)
        } else if self.at(Int) {
            let start = self.take_name();
            self.expect(Range, "'..' in a numeric range")?;
            let end = self.spelling(Int, "an integer range endpoint")?;
            TypeArgument::Range { start, end }
        } else if self.current().kind.is_word()
            && is_member(self.current().text)
            && self.versioned_path_ahead()
        {
            let path = self.member_path()?;
            let version = self.version()?;
            TypeArgument::Extension(OperationRef { path, version })
        } else {
            TypeArgument::Type(self.ty()?)
        };
        Ok(self.node(start, kind))
    }

    fn versioned_path_ahead(&self) -> bool {
        let mut offset = 1;
        while self.peek(offset).kind == Dot
            && self.peek(offset + 1).kind.is_word()
            && is_member(self.peek(offset + 1).text)
        {
            offset += 2;
        }
        self.peek(offset).kind == At
    }

    pub(super) fn arguments(&mut self, required: bool) -> Result<Vec<Argument<'s>>> {
        self.expect(LParen, "'('")?;
        self.entries(RParen, required, |parser| {
            let start = parser.start();
            let kind = if parser.property_ahead() {
                ArgumentKind::Named(parser.property()?.kind)
            } else {
                ArgumentKind::Positional(parser.expression()?)
            };
            Ok(parser.node(start, kind))
        })
    }

    pub(super) fn property_ahead(&self) -> bool {
        self.current().kind.is_word()
            && is_member(self.current().text)
            && self.peek(1).kind == Colon
    }

    pub(super) fn property_value(&mut self) -> Result<Expression<'s>> {
        let start = self.start();
        let kind = if self.all_of_ahead() {
            ExpressionKind::AllOf(self.all_of()?)
        } else if self.at(Int) && self.peek(1).text == "of" {
            let count = self.take_name();
            self.expect_word("of")?;
            ExpressionKind::Quorum {
                count,
                group: self.path()?,
            }
        } else if self.word("cancel") || self.word("escalate") {
            ExpressionKind::Failure(self.failure()?)
        } else {
            return self.expression();
        };
        Ok(self.node(start, kind))
    }

    fn all_of_ahead(&self) -> bool {
        self.word("all") && self.peek(1).text == "of"
    }

    fn all_of(&mut self) -> Result<Path<'s>> {
        self.expect_word("all")?;
        self.expect_word("of")?;
        self.path()
    }

    pub(super) fn failure(&mut self) -> Result<Node<Failure<'s>>> {
        let start = self.start();
        let action = if self.eat_word("cancel") {
            FailureAction::Cancel
        } else if self.eat_word("escalate") {
            FailureAction::Escalate
        } else {
            return Err(self.expected("'cancel' or 'escalate'"));
        };
        let reason = Box::new(self.parenthesized_expression()?);
        Ok(self.node(start, Failure { action, reason }))
    }

    pub(super) fn parenthesized_expression(&mut self) -> Result<Expression<'s>> {
        self.expect(LParen, "'('")?;
        let expr = self.expression()?;
        self.expect(RParen, "')'")?;
        Ok(expr)
    }

    pub(super) fn expression(&mut self) -> Result<Expression<'s>> {
        self.nested(|p| {
            if p.word("branch") || p.word("match") {
                let start = p.start();
                let dispatch = p.dispatch(BlockMode::Pure)?;
                Ok(p.node(start, ExpressionKind::Dispatch(dispatch)))
            } else {
                p.binary(1)
            }
        })
    }

    fn binary(&mut self, precedence: u8) -> Result<Expression<'s>> {
        if precedence == 6 {
            return self.unary();
        }
        let first = self.binary(precedence + 1)?;
        let mut rest = Vec::new();
        while let Some((level, operator)) = self.operator() {
            if level != precedence {
                break;
            }
            let operator = Node {
                span: self.bump().span,
                kind: operator,
            };
            let operand = self.binary(precedence + 1)?;
            rest.push(BinaryOperand { operator, operand });
        }
        if rest.is_empty() {
            Ok(first)
        } else {
            Ok(self.node(
                first.span.start,
                ExpressionKind::Binary {
                    first: Box::new(first),
                    rest,
                },
            ))
        }
    }

    fn operator(&self) -> Option<(u8, BinaryOperator)> {
        let operator = match self.current().kind {
            Or => (1, BinaryOperator::Or),
            And => (2, BinaryOperator::And),
            EqEq => (3, BinaryOperator::Eq),
            Ne => (3, BinaryOperator::Ne),
            Lt => (3, BinaryOperator::Lt),
            Le => (3, BinaryOperator::Le),
            Gt => (3, BinaryOperator::Gt),
            Ge => (3, BinaryOperator::Ge),
            Keyword if self.word("is") => (3, BinaryOperator::Is),
            Keyword if self.word("within") => (3, BinaryOperator::Within),
            Plus => (4, BinaryOperator::Add),
            Minus => (4, BinaryOperator::Sub),
            Star => (5, BinaryOperator::Mul),
            Slash => (5, BinaryOperator::Div),
            Percent => (5, BinaryOperator::Rem),
            _ => return None,
        };
        Some(operator)
    }

    fn unary(&mut self) -> Result<Expression<'s>> {
        let start = self.start();
        let mut operators = Vec::new();
        while let Some(operator) = match self.current().kind {
            Bang => Some(UnaryOperator::Not),
            Minus => Some(UnaryOperator::Negate),
            _ => None,
        } {
            operators.push(Node {
                kind: operator,
                span: self.bump().span,
            });
        }
        let operand = self.postfix()?;
        if operators.is_empty() {
            Ok(operand)
        } else {
            Ok(self.node(
                start,
                ExpressionKind::Unary {
                    operators,
                    operand: Box::new(operand),
                },
            ))
        }
    }

    fn postfix(&mut self) -> Result<Expression<'s>> {
        let base = self.primary()?;
        let mut suffixes = Vec::new();
        loop {
            let start = self.start();
            let suffix = if self.eat(Dot) {
                if self.at(Int) {
                    Postfix::TupleIndex(self.take_name())
                } else {
                    let member = self.member()?;
                    if member.kind == "settled"
                        && suffixes.is_empty()
                        && matches!(&base.kind, ExpressionKind::Name(name) if is_identifier(name.kind))
                    {
                        self.defer(self.span(start), DeferredFeature::Settled);
                    }
                    Postfix::Member(member)
                }
            } else if self.at(LParen) {
                Postfix::Call(self.arguments(false)?)
            } else if self.eat(LBracket) {
                let index = self.expression()?;
                self.expect(RBracket, "']'")?;
                Postfix::Index(index)
            } else {
                break;
            };
            suffixes.push(self.node(start, suffix));
        }
        if suffixes.is_empty() {
            Ok(base)
        } else {
            Ok(self.node(
                base.span.start,
                ExpressionKind::Postfix {
                    base: Box::new(base),
                    suffixes,
                },
            ))
        }
    }

    fn primary(&mut self) -> Result<Expression<'s>> {
        let start = self.start();
        let kind = if let Some(literal) = self.literal() {
            ExpressionKind::Literal(literal)
        } else if self.eat(LParen) {
            let leading_newline = self.at(Newline);
            self.newlines();
            let first = self.expression()?;
            if self.eat(Comma) {
                ExpressionKind::Tuple(self.tuple_tail(first, Self::expression)?)
            } else {
                if leading_newline {
                    return Err(self.expected("',' in a tuple"));
                }
                self.expect(RParen, "')'")?;
                ExpressionKind::Group(Box::new(first))
            }
        } else if self.eat(LBracket) {
            ExpressionKind::List(self.entries(RBracket, false, |p| {
                if p.all_of_ahead() {
                    let start = p.start();
                    let group = p.all_of()?;
                    Ok(p.node(start, ExpressionKind::AllOf(group)))
                } else {
                    p.expression()
                }
            })?)
        } else if self.at(LBrace) {
            ExpressionKind::Record(self.properties(LBrace, RBrace, false)?)
        } else if self.current().kind.is_word()
            && matches!(self.current().text, "frame_key" | "settled" | "some")
            && self.peek(1).kind == LParen
        {
            self.intrinsic()?
        } else if self.current().kind.is_word() && self.versioned_path_ahead() {
            ExpressionKind::Operation(self.operation()?.kind)
        } else {
            ExpressionKind::Name(self.root()?)
        };
        Ok(self.node(start, kind))
    }

    fn intrinsic(&mut self) -> Result<ExpressionKind<'s>> {
        let name = self.take_name();
        self.expect(LParen, "'('")?;
        let argument = match name.kind {
            "frame_key" => None,
            "settled" => {
                self.defer(name.span, DeferredFeature::Settled);
                let spelling = self.spelling(StringLiteral, "a string literal")?;
                Some(Box::new(Node {
                    span: spelling.span,
                    kind: ExpressionKind::Literal(Literal::String(spelling.kind)),
                }))
            }
            "some" => Some(Box::new(self.expression()?)),
            _ => unreachable!("intrinsic lookahead"),
        };
        self.expect(RParen, "')'")?;
        Ok(ExpressionKind::Intrinsic { name, argument })
    }

    fn tuple_tail<T>(
        &mut self,
        first: T,
        mut entry: impl FnMut(&mut Self) -> Result<T>,
    ) -> Result<Vec<T>> {
        let mut entries = vec![first];
        loop {
            self.newlines();
            entries.push(entry(self)?);
            if !self.eat(Comma) {
                break;
            }
        }
        self.newlines();
        self.expect(RParen, "')'")?;
        Ok(entries)
    }

    pub(super) fn literal(&mut self) -> Option<Literal<'s>> {
        let token = self.current();
        let literal = match token.kind {
            StringLiteral => Literal::String(token.text),
            Int => Literal::Int(token.text),
            Duration => Literal::Duration(token.text),
            Size => Literal::Size(token.text),
            Bool => Literal::Bool(token.text == "true"),
            NoneLiteral => Literal::None,
            _ => return None,
        };
        self.bump();
        Some(literal)
    }
}
