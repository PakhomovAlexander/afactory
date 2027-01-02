use std::collections::BTreeMap;

use afl_lang::{Span, ast::*};
use serde_json::{Value as Json, json};

use crate::catalog;
use crate::compiler::{Compiler, decode, expect, magnitude, properties};
use crate::model::{KeyProvenance, Scope};
use crate::{Result, Trust, Type, Value, error};

impl<'s> Compiler<'s> {
    pub(crate) fn lookup_path(&self, scope: &Scope, path: &Path<'_>) -> Result<Value> {
        let mut parts = path.kind.iter();
        let first = parts.next().expect("nonempty AST path");
        let mut value = self.name(scope, first)?;
        for member in parts {
            value = self.member(value, member)?;
        }
        if value.escaped_entry_handle {
            return Err(error(
                "E0407",
                path.span,
                "arm-local EntryHandle cannot escape its concurrent arm",
            ));
        }
        Ok(value)
    }

    fn name(&self, scope: &Scope, name: &Name<'_>) -> Result<Value> {
        if let Some(value) = scope.values.get(name.kind) {
            return Ok(value.clone());
        }
        let mut fields = BTreeMap::new();
        match name.kind {
            "policy" | "env" => {}
            "run" => {
                let mut run_id =
                    Value::new(Type::scalar("Identifier"), Trust::VerifiedOp, Json::Null);
                run_id.key_provenance = KeyProvenance::RunId;
                fields.insert("id".into(), run_id);
                for name in ["started_by", "requested_by"] {
                    fields.insert(
                        name.into(),
                        Value::new(Type::scalar("Principal"), Trust::VerifiedOp, Json::Null),
                    );
                }
            }
            _ => {
                return Err(error(
                    "E0201",
                    name.span,
                    format!("unknown reference `{}`", name.kind),
                ));
            }
        }
        Ok(Value::record(fields).reference(name.kind))
    }

    fn member(&self, base: Value, member: &Name<'_>) -> Result<Value> {
        if let Some(value) = base.fields.get(member.kind) {
            return Ok(value.clone());
        }
        let root = base.expression["ref"].as_str();
        let symbolic = match (root, member.kind) {
            (Some("policy"), name) => {
                crate::policy_value_type(name).map(|ty| (ty, Trust::PolicyLiteral))
            }
            (Some("env"), _) => Some((Type::scalar("Provider"), Trust::PolicyLiteral)),
            _ => None,
        };
        if let Some((ty, trust)) = symbolic {
            return Ok(Value::new(
                ty,
                trust,
                json!({"ref": format!("{}.{}", root.unwrap(), member.kind)}),
            ));
        }
        if base.receipt.is_some() && member.kind == "choice" {
            let mut value = Value::new(
                Type::scalar("Text"),
                base.trust,
                json!({"member": [&base.expression, &json!("choice")]}),
            );
            value.receipt = base.receipt;
            return Ok(value);
        }
        let ty = base
            .ty
            .fields()
            .and_then(|fields| fields.get(member.kind))
            .cloned()
            .ok_or_else(|| {
                error(
                    "E0201",
                    member.span,
                    format!("unknown field `{}`", member.kind),
                )
            })?;
        let mut value = Value::new(
            ty,
            base.trust,
            json!({"member": [base.expression, json!(member.kind)]}),
        );
        value.traps = base.traps;
        value.escaped_entry_handle = base.escaped_entry_handle && value.ty.contains_entry_handle();
        Ok(value)
    }

    pub(crate) fn record(&mut self, scope: &mut Scope, props: &'s [Property<'s>]) -> Result<Value> {
        properties(props)?;
        // Check evaluation order even though the result is a canonical record.
        let mut fields = BTreeMap::new();
        for prop in props {
            let value = self.expr(scope, &prop.kind.value)?;
            if value.escaped_entry_handle {
                return Err(error(
                    "E0407",
                    prop.span,
                    "arm-local EntryHandle cannot escape its concurrent arm",
                ));
            }
            fields.insert(prop.kind.name.kind.into(), value);
        }
        Ok(Value::record(fields))
    }

    pub(crate) fn expected_expr(
        &mut self,
        scope: &mut Scope,
        expression: &'s Expression<'s>,
        ty: &Type,
    ) -> Result<Value> {
        let value = self.expr(scope, expression)?;
        Self::expected_value(scope, value, ty, expression.span)
    }

    pub(crate) fn expected_value(
        scope: &mut Scope,
        mut value: Value,
        ty: &Type,
        span: Span,
    ) -> Result<Value> {
        if value.escaped_entry_handle {
            return Err(error(
                "E0407",
                span,
                "arm-local EntryHandle cannot escape its concurrent arm",
            ));
        }
        // Domain literals compile with a typed decoder; validation happens before use.
        if let (Type::Scalar(domain), Some(text)) = (ty, value.expression["literal"].as_str())
            && string_domain(domain)
            && value.ty == Type::scalar("Text")
        {
            if domain == catalog::SHA {
                let canonical = if crate::valid_git_sha(text) {
                    Some(text.to_owned())
                } else if text.bytes().all(|b| b.is_ascii_hexdigit()) {
                    match text.len() {
                        40 => Some(format!("sha1:{}", text.to_ascii_lowercase())),
                        64 => Some(format!("sha256:{}", text.to_ascii_lowercase())),
                        _ => None,
                    }
                } else {
                    None
                };
                let canonical = canonical
                    .ok_or_else(|| error("E0201", span, format!("invalid {domain} literal")))?;
                value.expression = json!({"literal": canonical});
            } else if !valid_refined_string(domain, text) {
                return Err(error("E0201", span, format!("invalid {domain} literal")));
            }
            value.ty = ty.clone();
        }
        Self::resolve_empty_type(&mut value, ty);
        expect(&value, ty, span)?;
        Ok(Self::coerce(scope, value, ty))
    }

    fn resolve_empty_type(value: &mut Value, ty: &Type) {
        resolve_empty(&mut value.ty, ty, &value.expression);
        if let Some(fields) = ty.fields() {
            for (name, field) in &mut value.fields {
                if let Some(ty) = fields.get(name) {
                    Self::resolve_empty_type(field, ty);
                }
            }
        }
    }

    fn coerce(scope: &mut Scope, mut value: Value, ty: &Type) -> Value {
        if &value.ty != ty && (ty.contains_union() || value.ty.contains_union()) {
            if coercion_can_fail(&value.ty, ty) {
                scope.depend_on(value.trust);
                value.traps = true;
            }
            value.expression = json!({"coerce": {
                "type": ty, "from": value.ty, "expression": value.expression
            }});
            value.ty = ty.clone();
            value.fields.clear();
        }
        value
    }

    pub(crate) fn expr(
        &mut self,
        scope: &mut Scope,
        expression: &'s Expression<'s>,
    ) -> Result<Value> {
        self.expr_with_result(scope, expression, None)
    }

    pub(crate) fn expr_with_result(
        &mut self,
        scope: &mut Scope,
        expression: &'s Expression<'s>,
        result: Option<&Type>,
    ) -> Result<Value> {
        let span = expression.span;
        let value = match &expression.kind {
            ExpressionKind::Literal(literal) => literal_value(*literal, span)?,
            ExpressionKind::Name(name) => self.name(scope, name)?,
            ExpressionKind::Group(inner) => self.expr_with_result(scope, inner, result)?,
            ExpressionKind::Tuple(items) | ExpressionKind::List(items) => {
                let values = items
                    .iter()
                    .map(|item| {
                        let value = self.expr(scope, item)?;
                        if value.escaped_entry_handle {
                            return Err(error(
                                "E0407",
                                item.span,
                                "arm-local EntryHandle cannot escape its concurrent arm",
                            ));
                        }
                        Ok(value)
                    })
                    .collect::<Result<Vec<_>>>()?;
                let tuple = matches!(expression.kind, ExpressionKind::Tuple(_));
                let ty = if tuple {
                    Type::Tuple(values.iter().map(|v| v.ty.clone()).collect())
                } else {
                    let mut ty = Type::Empty;
                    for value in &values {
                        ty = unify(&ty, &value.ty).ok_or_else(|| {
                            error("E0201", span, "list elements must have a common type")
                        })?;
                    }
                    Type::list(ty)
                };
                let mut result = aggregate(&values, ty);
                if tuple {
                    result.key_provenance = match values.as_slice() {
                        [first, ..] => match first.key_provenance {
                            KeyProvenance::FrameKey { concurrent_depth } => {
                                KeyProvenance::RunDisjoint { concurrent_depth }
                            }
                            KeyProvenance::RunId => match values.get(1).map(|v| v.key_provenance) {
                                Some(KeyProvenance::FrameKey { concurrent_depth }) => {
                                    KeyProvenance::EntityDisjoint { concurrent_depth }
                                }
                                _ => KeyProvenance::None,
                            },
                            _ => KeyProvenance::None,
                        },
                        _ => KeyProvenance::None,
                    };
                }
                result.expression = json!({(if tuple {"tuple"} else {"list"}): values.iter().map(|v| &v.expression).collect::<Vec<_>>()});
                result
            }
            ExpressionKind::Record(props) => self.record(scope, props)?,
            ExpressionKind::Intrinsic { name, argument } => match (name.kind, argument) {
                ("frame_key", None) => {
                    let mut value = Value::new(
                        Type::scalar("Identifier"),
                        Trust::VerifiedOp,
                        json!({"frame_key": true}),
                    );
                    value.key_provenance = KeyProvenance::FrameKey {
                        concurrent_depth: scope.concurrent_depth,
                    };
                    value
                }
                ("some", Some(inner)) => {
                    let inner = self.expr(scope, inner)?;
                    if inner.escaped_entry_handle {
                        return Err(error(
                            "E0407",
                            span,
                            "arm-local EntryHandle cannot escape its concurrent arm",
                        ));
                    }
                    let mut result = Value::new(
                        Type::Optional(Box::new(inner.ty)),
                        inner.trust,
                        json!({"some": inner.expression}),
                    );
                    result.traps = inner.traps;
                    result
                }
                ("settled", Some(inner)) => {
                    let Some(target) = crate::compiler::string(inner) else {
                        return Err(error(
                            "E0201",
                            inner.span,
                            "settled() requires a non-empty string literal target",
                        ));
                    };
                    if target.is_empty() {
                        return Err(error(
                            "E0201",
                            inner.span,
                            "settled() target cannot be empty",
                        ));
                    }
                    Value::new(
                        Type::scalar("Bool"),
                        Trust::VerifiedOp.meet(scope.pc),
                        json!({"settled": target}),
                    )
                }
                _ => return Err(error("E0901", span, "intrinsic is deferred beyond RC1")),
            },
            ExpressionKind::Unary { operators, operand } => {
                let mut operators = operators.iter().rev().peekable();
                let mut value = match &operand.kind {
                    ExpressionKind::Literal(Literal::Int(digits))
                        if digits.parse::<u64>() == Ok(i64::MIN.unsigned_abs())
                            && operators
                                .peek()
                                .is_some_and(|op| op.kind == UnaryOperator::Negate) =>
                    {
                        operators.next();
                        let mut value = Value::new(
                            Type::scalar("Int"),
                            Trust::Top,
                            json!({"literal": i64::MIN}),
                        );
                        value.range = Some((i64::MIN, i64::MIN));
                        value
                    }
                    _ => self.expr(scope, operand)?,
                };
                for op in operators {
                    let (ty, name) = match op.kind {
                        UnaryOperator::Not => ("Bool", "not"),
                        UnaryOperator::Negate => ("Int", "negate"),
                    };
                    expect(&value, &Type::scalar(ty), op.span)?;
                    if op.kind == UnaryOperator::Negate
                        && value.expression["literal"].as_i64() == Some(i64::MIN)
                    {
                        return Err(error("E0201", op.span, "constant negation overflows Int"));
                    }
                    let arg = value.expression;
                    value.expression = json!({"unary": name, "arg": arg});
                    value.traps |= op.kind == UnaryOperator::Negate;
                }
                value
            }
            ExpressionKind::Binary { first, rest } => {
                let mut value = self.expr(scope, first)?;
                for item in rest {
                    let rhs = self.expr(scope, &item.operand)?;
                    let operator = item.operator.kind;
                    if matches!(operator, BinaryOperator::And | BinaryOperator::Or) && rhs.traps {
                        scope.depend_on(value.trust);
                    }
                    value = self.binary(scope, value, operator, rhs, item.operator.span)?;
                    if value.traps {
                        scope.depend_on(value.trust);
                    }
                }
                value
            }
            ExpressionKind::Postfix { base, suffixes } => {
                if let ExpressionKind::Name(name) = &base.kind
                    && let [suffix] = suffixes.as_slice()
                    && let Postfix::Member(member) = &suffix.kind
                    && member.kind == "settled"
                    && (scope.obligations.contains(name.kind)
                        || (!matches!(name.kind, "in" | "policy" | "env" | "run")
                            && !scope.values.contains_key(name.kind))
                        || scope.values.get(name.kind).is_some_and(|v| {
                            v.ty == Type::Grant || !v.fields.contains_key("settled")
                        }))
                {
                    Value::new(
                        Type::scalar("Bool"),
                        Trust::VerifiedOp.meet(scope.pc),
                        json!({"settled": name.kind}),
                    )
                } else {
                    let mut value = self.expr(scope, base)?;
                    for suffix in suffixes {
                        value = match &suffix.kind {
                            Postfix::Member(name) => self.member(value, name)?,
                            Postfix::TupleIndex(index) => {
                                let n = index.kind.parse::<usize>().ok();
                                let ty = match (&value.ty, n) {
                                    (Type::Tuple(items), Some(n)) => items.get(n),
                                    _ => None,
                                }
                                .ok_or_else(|| {
                                    error("E0201", suffix.span, "tuple index is out of bounds")
                                })?
                                .clone();
                                let mut item = Value::new(
                                    ty,
                                    value.trust,
                                    json!({"tuple_index": [value.expression, json!(n)]}),
                                );
                                item.traps = value.traps;
                                item.escaped_entry_handle =
                                    value.escaped_entry_handle && item.ty.contains_entry_handle();
                                item
                            }
                            Postfix::Index(index) => {
                                let index =
                                    self.expected_expr(scope, index, &Type::scalar("Int"))?;
                                let Type::List(item) = value.ty else {
                                    return Err(error(
                                        "E0201",
                                        suffix.span,
                                        "indexing requires a list",
                                    ));
                                };
                                let mut item = Value::new(
                                    *item,
                                    value.trust.meet(index.trust),
                                    json!({"index": [value.expression, index.expression]}),
                                );
                                item.traps = true;
                                item.escaped_entry_handle =
                                    value.escaped_entry_handle && item.ty.contains_entry_handle();
                                item
                            }
                            Postfix::Call(_) => {
                                return Err(error(
                                    "E0201",
                                    suffix.span,
                                    "unknown pure function or method",
                                ));
                            }
                        };
                    }
                    value
                }
            }
            ExpressionKind::Dispatch(dispatch) => {
                self.pure_dispatch(scope, dispatch, span, result)?
            }
            _ => {
                return Err(error(
                    "E0201",
                    span,
                    "expression is only supported in a dedicated property",
                ));
            }
        };
        if value.traps {
            scope.depend_on(value.trust);
        }
        Ok(value)
    }

    fn binary(
        &self,
        scope: &mut Scope,
        mut lhs: Value,
        op: BinaryOperator,
        mut rhs: Value,
        span: Span,
    ) -> Result<Value> {
        use BinaryOperator::*;
        if lhs.escaped_entry_handle || rhs.escaped_entry_handle {
            return Err(error(
                "E0407",
                span,
                "arm-local EntryHandle cannot escape its concurrent arm",
            ));
        }
        let ints = lhs.ty == Type::scalar("Int") && rhs.ty == Type::scalar("Int");
        let boolean = Type::scalar("Bool");
        let text = Type::scalar("Text");
        let (name, ty, traps) = match op {
            Within => {
                let (operation, target) = self.check_within(&lhs, &rhs, span)?;
                lhs = Self::coerce(scope, lhs, &target);
                (operation, boolean, false)
            }
            Is if lhs.ty == Type::Receipt && rhs.ty == text => ("receipt_is", boolean, false),
            Eq | Ne | Is
                if (lhs.ty.accepts(&rhs.ty) || rhs.ty.accepts(&lhs.ty))
                    && lhs.ty.bindable()
                    && rhs.ty.bindable() =>
            {
                (if op == Ne { "ne" } else { "eq" }, boolean, false)
            }
            Lt | Le | Gt | Ge if ints => (
                match op {
                    Lt => "lt",
                    Le => "le",
                    Gt => "gt",
                    _ => "ge",
                },
                boolean,
                false,
            ),
            And | Or if lhs.ty == boolean && rhs.ty == boolean => {
                (if op == And { "and" } else { "or" }, boolean, false)
            }
            Add if (lhs.ty == text && stringify(&rhs.ty))
                || (rhs.ty == text && stringify(&lhs.ty)) =>
            {
                ("concat", text, false)
            }
            Add | Sub | Mul | Div | Rem if ints => {
                let name = match op {
                    Add => "add",
                    Sub => "sub",
                    Mul => "mul",
                    Div => "div",
                    _ => "rem",
                };
                let constant = lhs.expression["literal"]
                    .as_i64()
                    .zip(rhs.expression["literal"].as_i64());
                let checked = constant.and_then(|(a, b)| match op {
                    Add => a.checked_add(b),
                    Sub => a.checked_sub(b),
                    Mul => a.checked_mul(b),
                    Div => a.checked_div(b),
                    _ => a.checked_rem(b),
                });
                if constant.is_some() && checked.is_none() {
                    return Err(error("E0201", span, "constant arithmetic traps"));
                }
                (name, Type::scalar("Int"), checked.is_none())
            }
            _ => {
                return Err(error(
                    "E0201",
                    span,
                    format!(
                        "operator {op:?} does not accept {:?} and {:?}",
                        lhs.ty, rhs.ty
                    ),
                ));
            }
        };
        if matches!(name, "eq" | "ne") && lhs.ty != rhs.ty {
            // Prefer the union representation so the concrete operand selects an arm.
            let prefer_left = lhs.ty.contains_union() || !rhs.ty.contains_union();
            if lhs.ty.accepts(&rhs.ty) && (!rhs.ty.accepts(&lhs.ty) || prefer_left) {
                rhs = Self::coerce(scope, rhs, &lhs.ty);
            } else {
                lhs = Self::coerce(scope, lhs, &rhs.ty);
            }
        }
        let mut value = Value::new(
            ty,
            lhs.trust.meet(rhs.trust),
            json!({"binary": name, "lhs": lhs.expression, "rhs": rhs.expression}),
        );
        value.traps = traps || lhs.traps || rhs.traps;
        Ok(value)
    }

    pub(crate) fn check_within(
        &self,
        lhs: &Value,
        rhs: &Value,
        span: Span,
    ) -> Result<(&'static str, Type)> {
        lhs.ty
            .within_operation(&rhs.ty)
            .ok_or_else(|| error("E0201", span, "`within` needs a compatible typed allowlist"))
    }
}

pub(crate) fn literal_value(literal: Literal<'_>, span: Span) -> Result<Value> {
    let invalid = || error("E0201", span, "literal is outside its supported range");
    let (ty, literal) = match literal {
        Literal::String(s) => ("Text", json!(decode(s, span)?)),
        Literal::Bool(b) => ("Bool", json!(b)),
        Literal::Int(s) => ("Int", json!(s.parse::<i64>().map_err(|_| invalid())?)),
        Literal::Duration(s) => (
            "Duration",
            json!(
                magnitude(
                    s,
                    &[
                        ("ms", 1),
                        ("s", 1000),
                        ("m", 60_000),
                        ("h", 3_600_000),
                        ("d", 86_400_000)
                    ]
                )
                .ok_or_else(invalid)?
            ),
        ),
        Literal::Size(s) => (
            "Size",
            json!(
                magnitude(
                    s,
                    &[
                        ("TiB", 1 << 40),
                        ("GiB", 1 << 30),
                        ("MiB", 1 << 20),
                        ("KiB", 1 << 10)
                    ]
                )
                .ok_or_else(invalid)?
            ),
        ),
        Literal::None => {
            return Ok(Value::new(
                Type::Optional(Box::new(Type::Empty)),
                Trust::Top,
                json!({"literal": null}),
            ));
        }
    };
    let range = (ty == "Int")
        .then(|| literal.as_i64())
        .flatten()
        .map(|n| (n, n));
    let mut value = Value::new(Type::scalar(ty), Trust::Top, json!({"literal": literal}));
    value.range = range;
    Ok(value)
}

pub(crate) fn unify(lhs: &Type, rhs: &Type) -> Option<Type> {
    if lhs == &Type::Empty {
        return Some(rhs.clone());
    }
    if rhs == &Type::Empty {
        return Some(lhs.clone());
    }
    match (lhs, rhs) {
        (Type::List(lhs), Type::List(rhs)) => unify(lhs, rhs).map(Type::list),
        (Type::Optional(lhs), Type::Optional(rhs)) => {
            unify(lhs, rhs).map(|ty| Type::Optional(Box::new(ty)))
        }
        (Type::Record(lhs), Type::Record(rhs)) if lhs.len() == rhs.len() => Some(Type::Record(
            lhs.iter()
                .map(|(name, ty)| Some((name.clone(), unify(ty, rhs.get(name)?)?)))
                .collect::<Option<_>>()?,
        )),
        _ if lhs == rhs => Some(lhs.clone()),
        _ => None,
    }
}

fn aggregate(items: &[Value], ty: Type) -> Value {
    let mut value = Value::new(
        ty,
        items
            .iter()
            .fold(Trust::Top, |trust, v| trust.meet(v.trust)),
        Json::Null,
    );
    value.traps = items.iter().any(|item| item.traps);
    value.escaped_entry_handle = items.iter().any(|item| item.escaped_entry_handle);
    value
}

fn string_domain(domain: &str) -> bool {
    matches!(domain, catalog::REPO | catalog::SHA | catalog::BRANCH)
}

fn resolve_empty(ty: &mut Type, declared: &Type, expression: &Json) {
    match (ty, declared) {
        (ty, Type::Union(variants)) => {
            let mut matching = variants.iter().filter_map(|variant| {
                let mut candidate = ty.clone();
                resolve_empty(&mut candidate, variant, expression);
                variant.accepts(&candidate).then_some(candidate)
            });
            if let Some(candidate) = matching.next()
                && matching.next().is_none()
            {
                *ty = candidate;
            }
        }
        (Type::List(item), Type::List(declared)) => {
            if let Some(items) = expression["list"].as_array() {
                if items.is_empty() && **item == Type::Empty {
                    item.clone_from(declared);
                }
                for expression in items {
                    resolve_empty(item, declared, expression);
                }
            }
        }
        (Type::Optional(item), Type::Optional(declared)) => {
            if **item == Type::Empty && expression.get("literal").is_some_and(Json::is_null) {
                item.clone_from(declared);
            } else if let Some(inner) = expression.get("some") {
                resolve_empty(item, declared, inner);
            }
        }
        (Type::Tuple(items), Type::Tuple(declared)) => {
            if let Some(expressions) = expression["tuple"].as_array() {
                for ((item, declared), expression) in
                    items.iter_mut().zip(declared).zip(expressions)
                {
                    resolve_empty(item, declared, expression);
                }
            }
        }
        (Type::Record(fields) | Type::Schema(_, fields), declared) => {
            if let Some(declared) = declared.fields() {
                for (name, field) in fields {
                    if let (Some(declared), Some(expression)) =
                        (declared.get(name), expression["record"].get(name))
                    {
                        resolve_empty(field, declared, expression);
                    }
                }
            }
        }
        _ => {}
    }
}

fn coercion_can_fail(from: &Type, to: &Type) -> bool {
    match (from, to) {
        (Type::Union(arms), Type::Union(variants)) => arms
            .iter()
            .any(|arm| union_coercion_can_fail(arm, variants)),
        (Type::Union(_), Type::Optional(item)) if item.accepts(from) => {
            coercion_can_fail(from, item)
        }
        (Type::Union(arms), _) => arms.iter().any(|arm| coercion_can_fail(arm, to)),
        (Type::Optional(item), Type::Union(variants)) if **item == Type::Empty => {
            variants
                .iter()
                .filter(|arm| matches!(arm, Type::Optional(_)))
                .count()
                != 1
        }
        (_, Type::Union(variants)) => union_coercion_can_fail(from, variants),
        (Type::List(item), Type::List(_)) | (Type::Optional(item), Type::Optional(_))
            if **item == Type::Empty =>
        {
            false
        }
        (Type::List(from), Type::List(to)) | (Type::Optional(from), Type::Optional(to)) => {
            coercion_can_fail(from, to)
        }
        (_, Type::Optional(item)) if item.accepts(from) => coercion_can_fail(from, item),
        (Type::Tuple(from), Type::Tuple(to)) => from
            .iter()
            .zip(to)
            .any(|(from, to)| coercion_can_fail(from, to)),
        _ => from.fields().zip(to.fields()).is_some_and(|(from, to)| {
            from.iter().any(|(name, field)| {
                to.get(name)
                    .is_some_and(|target| coercion_can_fail(field, target))
            })
        }),
    }
}

fn union_coercion_can_fail(from: &Type, variants: &[Type]) -> bool {
    // Runtime coercion selects an exact member before considering compatible ones.
    if variants.contains(from) {
        return false;
    }
    let mut matching = variants.iter().filter(|arm| arm.accepts(from));
    matching
        .next()
        .is_none_or(|arm| matching.next().is_some() || coercion_can_fail(from, arm))
}

#[cfg(test)]
#[test]
fn lifting_into_an_ambiguous_optional_union_taints_the_continuation() {
    let int = Type::scalar("Int");
    let from = Type::list(int.clone());
    let to = Type::Optional(Box::new(Type::Union(vec![
        Type::list(Type::Union(vec![int.clone(), Type::scalar("Text")])),
        Type::list(Type::Union(vec![int, Type::scalar("Identifier")])),
    ])));
    let value = Value::new(from, Trust::Untrusted, json!({"ref": "in.raw"}));
    let mut scope = Scope::default();
    let widened = Compiler::coerce(&mut scope, value, &to);
    assert!(widened.traps);
    assert!(scope.dependent_continuation);
    assert_eq!(scope.pc, Trust::Untrusted);
}

/// Validate a string against its fully qualified refinement name.
pub fn valid_refined_string(domain: &str, value: &str) -> bool {
    let segment = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    };
    match domain {
        catalog::REPO => value
            .split_once('/')
            .is_some_and(|(owner, repo)| segment(owner) && segment(repo)),
        catalog::BRANCH => {
            value != "HEAD"
                && !value.starts_with('-')
                && !value.contains("..")
                && !value.ends_with('.')
                && value
                    .split('/')
                    .all(|part| segment(part) && !part.starts_with('.') && !part.ends_with(".lock"))
        }
        "@std/types@1.Email" => {
            value.len() <= 254
                && !value.chars().any(|c| c.is_whitespace() || c.is_control())
                && value.split_once('@').is_some_and(|(local, domain)| {
                    local.len() <= 64
                        && local.split('.').all(|part| {
                            !part.is_empty()
                                && part.chars().all(|c| {
                                    c.is_alphanumeric() || "!#$%&'*+/=?^_`{|}~-".contains(c)
                                })
                        })
                        && domain.contains('.')
                        && domain.split('.').all(|label| {
                            !label.is_empty()
                                && !label.starts_with('-')
                                && !label.ends_with('-')
                                && label.chars().all(|c| c.is_alphanumeric() || c == '-')
                        })
                        && valid_email_domain_length(domain)
                })
        }
        "@std/types@1.Slug" => {
            value.len() <= 128
                && value.split('-').all(|part| {
                    !part.is_empty()
                        && part
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                })
        }
        "@std/types@1.DateIso" => valid_date_iso(value),
        _ => false,
    }
}

fn valid_email_domain_length(domain: &str) -> bool {
    // A nonnumeric suffix keeps URL parsing from treating the domain as IPv4.
    let Ok(url::Host::Domain(ascii)) = url::Host::parse(&format!("{domain}.a")) else {
        return false;
    };
    ascii.strip_suffix(".a").is_some_and(|domain| {
        domain.len() <= 253
            && domain
                .split('.')
                .all(|label| !label.is_empty() && label.len() <= 63)
    })
}

fn valid_date_iso(value: &str) -> bool {
    if value.len() != 10
        || !value.bytes().enumerate().all(|(index, byte)| match index {
            4 | 7 => byte == b'-',
            _ => byte.is_ascii_digit(),
        })
    {
        return false;
    }
    let year = value[..4].parse::<u16>().unwrap();
    let month = value[5..7].parse::<u8>().unwrap();
    let day = value[8..].parse::<u8>().unwrap();
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    year != 0 && (1..=days).contains(&day)
}

fn stringify(ty: &Type) -> bool {
    matches!(ty, Type::Scalar(s) if matches!(s.as_str(), "Text" | "Int" | "Bool" | "Duration" |
        "Principal" | "Digest" | "Uri" | "Identifier") || s.starts_with("@std/types@1.") || string_domain(s))
}

#[cfg(test)]
#[test]
fn annotations_fill_only_empty_parts_of_inferred_types() {
    let list = |item| Type::List(Box::new(item));
    let record =
        |items, label| Type::Record([("items".into(), items), ("label".into(), label)].into());
    let (int, text, identifier) = (
        Type::scalar("Int"),
        Type::scalar("Text"),
        Type::scalar("Identifier"),
    );
    for (inferred, declared, expression, resolved) in [
        (
            list(Type::Empty),
            list(int.clone()),
            json!({"list": []}),
            list(int.clone()),
        ),
        (
            record(list(Type::Empty), identifier.clone()),
            record(list(int.clone()), text.clone()),
            json!({"record": {"items": {"list": []}, "label": {"ref": "run.id"}}}),
            record(list(int), identifier.clone()),
        ),
        (
            identifier.clone(),
            text,
            json!({"ref": "run.id"}),
            identifier,
        ),
    ] {
        let mut ty = inferred;
        resolve_empty(&mut ty, &declared, &expression);
        assert_eq!(ty, resolved);
    }
}

#[cfg(test)]
#[test]
fn email_checks_ascii_domain_length() {
    let label = "a".repeat(63);
    let email = |last| format!("a@é.{label}.{label}.{label}.{}", "a".repeat(last));
    assert!(valid_refined_string("@std/types@1.Email", &email(53)));
    assert!(!valid_refined_string("@std/types@1.Email", &email(54)));
}
