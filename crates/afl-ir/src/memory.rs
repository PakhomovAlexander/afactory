//! Static verification of `Memory` declarations (`KeyValue<K, V>`, `EventLog<T>`),
//! memory operations, and conservative `E0407` conflict checks across scopes.

use std::collections::BTreeMap;

use afl_lang::{Span, ast::*};
use serde_json::{Value as Json, json};

use crate::compiler::{Compiler, Props, duration, only, path_text, properties, required};
use crate::model::{Bound, Scope};
use crate::steps::validate_timing;
use crate::{Result, Trust, Type, Value, error};

#[derive(Clone, Debug)]
pub(crate) enum MemoryKind {
    KeyValue { key: Type, value: Type },
    EventLog { item: Type },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MemoryScopeKind {
    Run,
    Entity,
}

#[derive(Clone, Debug)]
pub(crate) struct MemoryBinding {
    pub path: String,
    pub kind: MemoryKind,
    pub scope: MemoryScopeKind,
    pub min_trust: Trust,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MemoryAccessKind {
    Read,
    KvBlindPut { disjoint_key: bool },
    KvCasPut,
    EventLogAppend,
}

#[derive(Clone, Debug)]
pub(crate) struct MemoryAccess {
    pub memory: String,
    pub kind: MemoryAccessKind,
    pub span: Span,
}

/// Conservative concurrent conflict check for `parallel` arms and `for_each(parallel > 1)`.
///
/// Permits only:
/// - R-R (`Read` + `Read`)
/// - Disjoint-key `KeyValue` blind `put` (`KvBlindPut { disjoint_key: true }` pairs)
/// - Concurrent `EventLog.append_entry` (`EventLogAppend` pairs)
pub(crate) fn conflict_concurrent(a: MemoryAccessKind, b: MemoryAccessKind) -> bool {
    !matches!(
        (a, b),
        (MemoryAccessKind::Read, MemoryAccessKind::Read)
            | (
                MemoryAccessKind::KvBlindPut { disjoint_key: true },
                MemoryAccessKind::KvBlindPut { disjoint_key: true },
            )
            | (
                MemoryAccessKind::EventLogAppend,
                MemoryAccessKind::EventLogAppend,
            )
    )
}

/// Conservative overlap check between hooks and their enclosing scope (or across hooks).
/// Only concurrent reads are permitted.
pub(crate) fn conflict_hook(a: MemoryAccessKind, b: MemoryAccessKind) -> bool {
    !matches!((a, b), (MemoryAccessKind::Read, MemoryAccessKind::Read))
}

pub(crate) fn check_parallel_accesses(arms: &[Vec<MemoryAccess>]) -> Result<()> {
    for (i, left) in arms.iter().enumerate() {
        for right in &arms[i + 1..] {
            for a in left {
                for b in right {
                    if a.memory == b.memory && conflict_concurrent(a.kind, b.kind) {
                        return Err(error(
                            "E0407",
                            b.span,
                            format!(
                                "conflicting concurrent memory access to `{}` across parallel arms",
                                a.memory
                            ),
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn check_concurrent_loop_accesses(accesses: &[MemoryAccess]) -> Result<()> {
    for (i, a) in accesses.iter().enumerate() {
        for b in &accesses[i..] {
            if a.memory == b.memory && conflict_concurrent(a.kind, b.kind) {
                return Err(error(
                    "E0407",
                    b.span,
                    format!(
                        "conflicting concurrent memory access to `{}` across for_each iterations",
                        a.memory
                    ),
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn check_hook_accesses(
    scope_accesses: &[MemoryAccess],
    hooks: &[Vec<MemoryAccess>],
) -> Result<()> {
    for (i, hook) in hooks.iter().enumerate() {
        for h in hook {
            for s in scope_accesses {
                if h.memory == s.memory && conflict_hook(h.kind, s.kind) {
                    return Err(error(
                        "E0407",
                        h.span,
                        format!(
                            "hook memory access to `{}` conflicts with enclosing scope",
                            h.memory
                        ),
                    ));
                }
            }
        }
        for other in &hooks[i + 1..] {
            for a in hook {
                for b in other {
                    if a.memory == b.memory && conflict_hook(a.kind, b.kind) {
                        return Err(error(
                            "E0407",
                            b.span,
                            format!("conflicting memory access to `{}` across hooks", a.memory),
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

impl<'s> Compiler<'s> {
    pub(crate) fn memory_decl(
        &mut self,
        scope: &mut Scope,
        path: &str,
        name: &Name<'s>,
        ty: &'s afl_lang::ast::Type<'s>,
        props: &'s [Property<'s>],
        span: Span,
    ) -> Result<()> {
        let kind = self.resolve_memory_kind(ty)?;
        let props = properties(props)?;
        only(&props, &["scope", "min_trust", "retention"])?;

        let scope_expr = required(&props, "scope", span, "E0201")?;
        let (scope_kind, scope_json) = self.resolve_memory_scope(scope, scope_expr)?;

        let min_trust = match props.get("min_trust") {
            Some(expr) => parse_trust(expr)?,
            None => Trust::TaskOutput,
        };
        let retention_ms = props
            .get("retention")
            .map(|expr| duration(expr))
            .transpose()?;

        let mut operands = match &kind {
            MemoryKind::KeyValue { key, value } => json!({
                "name": name.kind,
                "kind": "key_value",
                "key_type": key,
                "value_type": value,
                "scope": scope_json,
                "min_trust": min_trust,
            }),
            MemoryKind::EventLog { item } => json!({
                "name": name.kind,
                "kind": "event_log",
                "value_type": item,
                "scope": scope_json,
                "min_trust": min_trust,
            }),
        };
        if let Some(ms) = retention_ms {
            operands["retention_ms"] = json!(ms);
        }

        if scope.memories.contains_key(name.kind) || scope.values.contains_key(name.kind) {
            return Err(error(
                "E0102",
                name.span,
                format!("duplicate name `{}`", name.kind),
            ));
        }
        self.emit(path, "memory", operands, span)?;
        scope.memories.insert(
            name.kind.into(),
            MemoryBinding {
                path: path.into(),
                kind,
                scope: scope_kind,
                min_trust,
            },
        );
        Ok(())
    }

    pub(crate) fn memory_call(
        &mut self,
        scope: &mut Scope,
        path: &str,
        binding: &MemoryBinding,
        operation: &str,
        mut props: Props<'s>,
        span: Span,
    ) -> Result<(Value, Bound)> {
        let mut timing = Props::new();
        for key in ["timeout", "retries", "retry_backoff", "cancel_grace"] {
            if let Some(expr) = props.remove(key) {
                timing.insert(key, expr);
            }
        }
        validate_timing(&timing)?;
        let timeout_ms = timing
            .get("timeout")
            .map(|expr| duration(expr))
            .transpose()?
            .unwrap_or(60_000);
        let bound = Bound {
            active_ms: timeout_ms,
            ..Bound::default()
        };

        let result_trust = binding.min_trust.meet(scope.pc);
        match (&binding.kind, operation) {
            (
                MemoryKind::KeyValue {
                    key: key_ty,
                    value: val_ty,
                },
                "get",
            ) => {
                only(&props, &["key"])?;
                let key =
                    self.expected_expr(scope, required(&props, "key", span, "E0201")?, key_ty)?;
                scope.memory_accesses.push(MemoryAccess {
                    memory: binding.path.clone(),
                    kind: MemoryAccessKind::Read,
                    span,
                });
                self.emit(
                    path,
                    "call",
                    json!({
                        "operation": "@std/memory@1.kv.get@1",
                        "memory": binding.path,
                        "args": {"key": key},
                        "timing": {"timeout_ms": timeout_ms},
                        "pc_entry": scope.pc,
                    }),
                    span,
                )?;
                let mut fields = BTreeMap::new();
                fields.insert(
                    "found".into(),
                    Value::new(Type::scalar("Bool"), result_trust, Json::Null),
                );
                fields.insert(
                    "value".into(),
                    Value::new(
                        Type::Optional(Box::new(val_ty.clone())),
                        result_trust,
                        Json::Null,
                    ),
                );
                fields.insert(
                    "version".into(),
                    Value::new(Type::scalar("Int"), result_trust, Json::Null),
                );
                Ok((Value::record(fields).reference(path), bound))
            }
            (
                MemoryKind::KeyValue {
                    key: key_ty,
                    value: val_ty,
                },
                "put",
            ) => {
                only(&props, &["key", "value"])?;
                if scope.optional_arm {
                    return Err(error(
                        "E0407",
                        span,
                        "memory writes are forbidden inside optional parallel arms",
                    ));
                }
                let key_expr = required(&props, "key", span, "E0201")?;
                let key = self.expected_expr(scope, key_expr, key_ty)?;
                let value =
                    self.expected_expr(scope, required(&props, "value", span, "E0201")?, val_ty)?;
                if !value.trust.meet(scope.pc).satisfies(binding.min_trust) {
                    return Err(error(
                        "E0401",
                        span,
                        "memory write value does not satisfy min_trust",
                    ));
                }
                let disjoint_key = is_disjoint_kv_key(binding.scope, key_expr);
                scope.memory_accesses.push(MemoryAccess {
                    memory: binding.path.clone(),
                    kind: MemoryAccessKind::KvBlindPut { disjoint_key },
                    span,
                });
                self.emit(
                    path,
                    "call",
                    json!({
                        "operation": "@std/memory@1.kv.put@1",
                        "memory": binding.path,
                        "deferred": scope.deferred_outbox,
                        "disjoint_key": disjoint_key,
                        "args": {"key": key, "value": value},
                        "timing": {"timeout_ms": timeout_ms},
                        "pc_entry": scope.pc,
                    }),
                    span,
                )?;
                let mut fields = BTreeMap::new();
                if scope.deferred_outbox {
                    fields.insert(
                        "deferred".into(),
                        Value::new(Type::scalar("Bool"), result_trust, Json::Null),
                    );
                } else {
                    fields.insert(
                        "version".into(),
                        Value::new(Type::scalar("Int"), result_trust, Json::Null),
                    );
                }
                Ok((Value::record(fields).reference(path), bound))
            }
            (
                MemoryKind::KeyValue {
                    key: key_ty,
                    value: val_ty,
                },
                "cas_put",
            ) => {
                only(
                    &props,
                    &["idempotency_key", "key", "expected_version", "value"],
                )?;
                if scope.optional_arm {
                    return Err(error(
                        "E0407",
                        span,
                        "memory writes are forbidden inside optional parallel arms",
                    ));
                }
                if scope.deferred_outbox {
                    return Err(error(
                        "E0407",
                        span,
                        "cas_put is forbidden inside concurrent outboxes",
                    ));
                }
                let idem_expr = required(&props, "idempotency_key", span, "E0201")?;
                let idem = self.expr(scope, idem_expr)?;
                if !matches!(
                    &idem.ty,
                    Type::Scalar(name) if name == "Identifier" || name == "Text"
                ) {
                    return Err(error(
                        "E0201",
                        idem_expr.span,
                        "idempotency_key must be Identifier or Text",
                    ));
                }
                let key =
                    self.expected_expr(scope, required(&props, "key", span, "E0201")?, key_ty)?;
                let expected_version = self.expected_expr(
                    scope,
                    required(&props, "expected_version", span, "E0201")?,
                    &Type::scalar("Int"),
                )?;
                let value =
                    self.expected_expr(scope, required(&props, "value", span, "E0201")?, val_ty)?;
                if !value.trust.meet(scope.pc).satisfies(binding.min_trust) {
                    return Err(error(
                        "E0401",
                        span,
                        "memory cas_put value does not satisfy min_trust",
                    ));
                }
                scope.memory_accesses.push(MemoryAccess {
                    memory: binding.path.clone(),
                    kind: MemoryAccessKind::KvCasPut,
                    span,
                });
                self.emit(
                    path,
                    "call",
                    json!({
                        "operation": "@std/memory@1.kv.cas_put@1",
                        "memory": binding.path,
                        "args": {
                            "idempotency_key": idem,
                            "key": key,
                            "expected_version": expected_version,
                            "value": value,
                        },
                        "timing": {"timeout_ms": timeout_ms},
                        "pc_entry": scope.pc,
                    }),
                    span,
                )?;
                let mut fields = BTreeMap::new();
                fields.insert(
                    "committed".into(),
                    Value::new(Type::scalar("Bool"), result_trust, Json::Null),
                );
                fields.insert(
                    "version".into(),
                    Value::new(Type::scalar("Int"), result_trust, Json::Null),
                );
                Ok((Value::record(fields).reference(path), bound))
            }
            (MemoryKind::EventLog { item: item_ty }, "recent") => {
                only(&props, &["limit"])?;
                let limit = self.expected_expr(
                    scope,
                    required(&props, "limit", span, "E0201")?,
                    &Type::scalar("Int"),
                )?;
                scope.memory_accesses.push(MemoryAccess {
                    memory: binding.path.clone(),
                    kind: MemoryAccessKind::Read,
                    span,
                });
                self.emit(
                    path,
                    "call",
                    json!({
                        "operation": "@std/memory@1.event_log.recent@1",
                        "memory": binding.path,
                        "args": {"limit": limit},
                        "timing": {"timeout_ms": timeout_ms},
                        "pc_entry": scope.pc,
                    }),
                    span,
                )?;
                let mut fields = BTreeMap::new();
                fields.insert(
                    "entries".into(),
                    Value::new(Type::list(item_ty.clone()), result_trust, Json::Null),
                );
                fields.insert(
                    "summary".into(),
                    Value::new(Type::scalar("Text"), result_trust, Json::Null),
                );
                Ok((Value::record(fields).reference(path), bound))
            }
            (MemoryKind::EventLog { item: item_ty }, "append_entry") => {
                only(&props, &["idempotency_key", "entry"])?;
                if scope.optional_arm {
                    return Err(error(
                        "E0407",
                        span,
                        "memory writes are forbidden inside optional parallel arms",
                    ));
                }
                let idem_expr = required(&props, "idempotency_key", span, "E0201")?;
                let idem = self.expr(scope, idem_expr)?;
                if !matches!(
                    &idem.ty,
                    Type::Scalar(name) if name == "Identifier" || name == "Text"
                ) {
                    return Err(error(
                        "E0201",
                        idem_expr.span,
                        "idempotency_key must be Identifier or Text",
                    ));
                }
                let entry =
                    self.expected_expr(scope, required(&props, "entry", span, "E0201")?, item_ty)?;
                if !entry.trust.meet(scope.pc).satisfies(binding.min_trust) {
                    return Err(error(
                        "E0401",
                        span,
                        "memory event_log entry does not satisfy min_trust",
                    ));
                }
                scope.memory_accesses.push(MemoryAccess {
                    memory: binding.path.clone(),
                    kind: MemoryAccessKind::EventLogAppend,
                    span,
                });
                self.emit(
                    path,
                    "call",
                    json!({
                        "operation": "@std/memory@1.event_log.append_entry@1",
                        "memory": binding.path,
                        "deferred": scope.deferred_outbox,
                        "args": {"idempotency_key": idem, "entry": entry},
                        "timing": {"timeout_ms": timeout_ms},
                        "pc_entry": scope.pc,
                    }),
                    span,
                )?;
                let mut fields = BTreeMap::new();
                if scope.deferred_outbox {
                    fields.insert(
                        "handle".into(),
                        Value::new(Type::scalar("EntryHandle"), result_trust, Json::Null),
                    );
                } else {
                    fields.insert(
                        "seq".into(),
                        Value::new(Type::scalar("Int"), result_trust, Json::Null),
                    );
                }
                Ok((Value::record(fields).reference(path), bound))
            }
            _ => Err(error(
                "E0201",
                span,
                format!("unknown memory operation `{operation}`"),
            )),
        }
    }

    fn resolve_memory_kind(&self, ty: &afl_lang::ast::Type<'_>) -> Result<MemoryKind> {
        let TypeKind::Named { path, args } = &ty.kind else {
            return Err(error(
                "E0201",
                ty.span,
                "memory type must be KeyValue<K, V> or EventLog<T>",
            ));
        };
        let name = path_text(path);
        match (name.as_str(), args.as_slice()) {
            ("KeyValue", [k, v]) => {
                let (TypeArgument::Type(k), TypeArgument::Type(v)) = (&k.kind, &v.kind) else {
                    return Err(error(
                        "E0201",
                        ty.span,
                        "KeyValue requires key and value types",
                    ));
                };
                let key = self.resolve_type(k)?;
                let value = self.resolve_type(v)?;
                if !key.bindable() || !value.bindable() {
                    return Err(error(
                        "E0201",
                        ty.span,
                        "KeyValue types cannot carry authority handles",
                    ));
                }
                Ok(MemoryKind::KeyValue { key, value })
            }
            ("EventLog", [t]) => {
                let TypeArgument::Type(t) = &t.kind else {
                    return Err(error("E0201", ty.span, "EventLog requires an item type"));
                };
                let item = self.resolve_type(t)?;
                if !item.bindable() {
                    return Err(error(
                        "E0201",
                        ty.span,
                        "EventLog item type cannot carry authority handles",
                    ));
                }
                Ok(MemoryKind::EventLog { item })
            }
            _ => Err(error(
                "E0201",
                ty.span,
                "memory type must be KeyValue<K, V> or EventLog<T>",
            )),
        }
    }

    fn resolve_memory_scope(
        &mut self,
        scope: &mut Scope,
        expr: &'s Expression<'s>,
    ) -> Result<(MemoryScopeKind, Json)> {
        if let ExpressionKind::Name(name) = &expr.kind
            && name.kind == "run"
        {
            return Ok((MemoryScopeKind::Run, json!({"kind": "run"})));
        }
        if let ExpressionKind::Postfix { base, suffixes } = &expr.kind
            && matches!(&base.kind, ExpressionKind::Name(name) if name.kind == "entity")
            && let [suffix] = suffixes.as_slice()
            && let Postfix::Call(args) = &suffix.kind
            && let [arg] = args.as_slice()
            && let ArgumentKind::Positional(key_expr) = &arg.kind
        {
            let key_value = match &key_expr.kind {
                ExpressionKind::Tuple(items) => {
                    if items.is_empty() {
                        return Err(error(
                            "E0201",
                            key_expr.span,
                            "entity memory scope tuple cannot be empty",
                        ));
                    }
                    let mut expressions = Vec::with_capacity(items.len());
                    for item in items {
                        let value = self.expr(scope, item)?;
                        check_entity_scope_part(&value, scope.pc, item.span)?;
                        expressions.push(value.expression);
                    }
                    json!({"tuple": expressions})
                }
                _ => {
                    let value = self.expr(scope, key_expr)?;
                    check_entity_scope_part(&value, scope.pc, key_expr.span)?;
                    value.expression
                }
            };
            return Ok((
                MemoryScopeKind::Entity,
                json!({"kind": "entity", "key": key_value}),
            ));
        }
        Err(error(
            "E0201",
            expr.span,
            "memory scope must be `run` or `entity(...)`",
        ))
    }
}

fn check_entity_scope_part(value: &Value, pc: Trust, span: Span) -> Result<()> {
    if !value.ty.bindable() {
        return Err(error(
            "E0201",
            span,
            "entity memory scope key cannot carry authority handles",
        ));
    }
    let trusted = value.trust.meet(pc).satisfies(Trust::VerifiedOp)
        || value
            .within
            .as_deref()
            .is_some_and(|allowlist| allowlist.starts_with("policy."));
    if !trusted {
        return Err(error(
            "E0401",
            span,
            "entity memory scope key requires VerifiedOp or within policy.*",
        ));
    }
    Ok(())
}

fn parse_trust(expr: &Expression<'_>) -> Result<Trust> {
    let ExpressionKind::Name(name) = &expr.kind else {
        return Err(error("E0201", expr.span, "expected a Trust level"));
    };
    match name.kind {
        "Untrusted" => Ok(Trust::Untrusted),
        "TaskOutput" => Ok(Trust::TaskOutput),
        "VerifiedOp" => Ok(Trust::VerifiedOp),
        "PolicyLiteral" => Ok(Trust::PolicyLiteral),
        "HumanSigned" => Ok(Trust::HumanSigned),
        _ => Err(error("E0201", expr.span, "unknown Trust level")),
    }
}

fn unwrap_group<'a>(mut expr: &'a Expression<'a>) -> &'a Expression<'a> {
    while let ExpressionKind::Group(inner) = &expr.kind {
        expr = inner;
    }
    expr
}

fn is_frame_key(expr: &Expression<'_>) -> bool {
    matches!(
        &unwrap_group(expr).kind,
        ExpressionKind::Intrinsic { name, argument: None } if name.kind == "frame_key"
    )
}

fn is_run_id(expr: &Expression<'_>) -> bool {
    matches!(
        &unwrap_group(expr).kind,
        ExpressionKind::Postfix { base, suffixes }
            if matches!(&unwrap_group(base).kind, ExpressionKind::Name(name) if name.kind == "run")
                && matches!(
                    suffixes.as_slice(),
                    [suffix] if matches!(&suffix.kind, Postfix::Member(member) if member.kind == "id")
                )
    )
}

/// Statically verifies whether a `KeyValue.put` key is provably disjoint across
/// concurrent arms/iterations:
/// - `scope: run`: prefixed by `frame_key()`
/// - `scope: entity(...)`: explicit composite `(run.id, frame_key(), ...)` partition key
fn is_disjoint_kv_key(scope: MemoryScopeKind, expr: &Expression<'_>) -> bool {
    let expr = unwrap_group(expr);
    match scope {
        MemoryScopeKind::Run => {
            if is_frame_key(expr) {
                return true;
            }
            match &expr.kind {
                ExpressionKind::Binary { first, rest }
                    if rest
                        .iter()
                        .all(|item| item.operator.kind == BinaryOperator::Add) =>
                {
                    is_frame_key(first)
                }
                ExpressionKind::Tuple(items) => items.first().is_some_and(is_frame_key),
                _ => false,
            }
        }
        MemoryScopeKind::Entity => match &expr.kind {
            ExpressionKind::Tuple(items) => {
                items.len() >= 2 && is_run_id(&items[0]) && is_frame_key(&items[1])
            }
            ExpressionKind::Binary { first, rest }
                if rest
                    .iter()
                    .all(|item| item.operator.kind == BinaryOperator::Add) =>
            {
                is_run_id(first) && rest.iter().any(|item| is_frame_key(&item.operand))
            }
            _ => false,
        },
    }
}
