//! Static verification of `Memory` declarations (`KeyValue<K, V>`, `EventLog<T>`),
//! memory operations, and conservative `E0407` conflict checks across scopes.

use std::collections::BTreeMap;

use afl_lang::{Span, ast::*};
use serde_json::{Value as Json, json};

use crate::compiler::{Compiler, Props, duration, only, path_text, properties, required};
use crate::model::{Bound, KeyProvenance, Scope};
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

/// Conservative durable Memory identity shared across distinct lexical declarations.
///
/// At runtime the reducer keys durable Memory tables by `(scope_key, memory_name)`.
/// `run` and `entity(...)` scopes are cryptographically domain-separated and cannot
/// collide, whereas two `entity(...)` declarations with the same declaration name may
/// evaluate to the same entity key at runtime and therefore conservatively alias.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MemoryIdentity {
    pub scope: MemoryScopeKind,
    pub name: String,
}

#[derive(Clone, Debug)]
pub(crate) struct MemoryBinding {
    pub path: String,
    pub identity: MemoryIdentity,
    pub kind: MemoryKind,
    pub scope: MemoryScopeKind,
    pub scope_trust: Trust,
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
    pub memory: MemoryIdentity,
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

/// Rejects reading a Memory inside a concurrent barrier (`concurrent_depth > 0`)
/// when the same arm has already emitted a deferred write to that Memory.
pub(crate) fn check_read_not_after_write_in_barrier(
    scope: &Scope,
    memory: &MemoryIdentity,
    span: Span,
) -> Result<()> {
    if scope.concurrent_depth > 0
        && scope
            .memory_accesses
            .iter()
            .any(|prev| prev.memory == *memory && !matches!(prev.kind, MemoryAccessKind::Read))
    {
        return Err(error(
            "E0407",
            span,
            format!(
                "cannot read memory `{}` inside a concurrent barrier after writing to it in the same arm",
                memory.name
            ),
        ));
    }
    Ok(())
}

/// Rejects any read in `incoming` targeting a Memory that already has a prior
/// deferred write in `prior` within the same concurrent barrier arm.
pub(crate) fn check_read_after_write_in_barrier(
    prior: &[MemoryAccess],
    incoming: &[MemoryAccess],
) -> Result<()> {
    for read in incoming
        .iter()
        .filter(|access| matches!(access.kind, MemoryAccessKind::Read))
    {
        if prior
            .iter()
            .any(|prev| prev.memory == read.memory && !matches!(prev.kind, MemoryAccessKind::Read))
        {
            return Err(error(
                "E0407",
                read.span,
                format!(
                    "cannot read memory `{}` inside a concurrent barrier after writing to it in the same arm",
                    read.memory.name
                ),
            ));
        }
    }
    Ok(())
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
                                a.memory.name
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
                        a.memory.name
                    ),
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn check_parallel_hook_accesses(
    arm_accesses: &[Vec<MemoryAccess>],
    arm_hooks: &[Vec<Vec<MemoryAccess>>],
) -> Result<()> {
    for (i, hooks_i) in arm_hooks.iter().enumerate() {
        for (j, mem_j) in arm_accesses.iter().enumerate() {
            if i == j {
                continue;
            }
            for hook in hooks_i {
                for h in hook {
                    for m in mem_j {
                        if h.memory == m.memory && conflict_hook(h.kind, m.kind) {
                            return Err(error(
                                "E0407",
                                h.span,
                                format!(
                                    "hook memory access to `{}` conflicts with sibling parallel arm",
                                    h.memory.name
                                ),
                            ));
                        }
                    }
                }
            }
        }
        for hooks_j in &arm_hooks[i + 1..] {
            for hook_a in hooks_i {
                for a in hook_a {
                    for hook_b in hooks_j {
                        for b in hook_b {
                            if a.memory == b.memory && conflict_hook(a.kind, b.kind) {
                                return Err(error(
                                    "E0407",
                                    b.span,
                                    format!(
                                        "conflicting hook memory access to `{}` across parallel arms",
                                        a.memory.name
                                    ),
                                ));
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn check_concurrent_loop_hook_accesses(
    body_accesses: &[MemoryAccess],
    body_hooks: &[Vec<MemoryAccess>],
) -> Result<()> {
    for (i, hook) in body_hooks.iter().enumerate() {
        for h in hook {
            for s in body_accesses {
                if h.memory == s.memory && conflict_hook(h.kind, s.kind) {
                    return Err(error(
                        "E0407",
                        h.span,
                        format!(
                            "hook memory access to `{}` conflicts with concurrent for_each body",
                            h.memory.name
                        ),
                    ));
                }
            }
        }
        for other in &body_hooks[i..] {
            for a in hook {
                for b in other {
                    if a.memory == b.memory && conflict_hook(a.kind, b.kind) {
                        return Err(error(
                            "E0407",
                            b.span,
                            format!(
                                "conflicting hook memory access to `{}` across concurrent for_each iterations",
                                a.memory.name
                            ),
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn hook_write(accesses: &[MemoryAccess]) -> Option<Span> {
    accesses
        .iter()
        .find(|access| access.kind != MemoryAccessKind::Read)
        .map(|access| access.span)
}

pub(crate) fn check_hook_write_in_arm(scope: &Scope, write: Option<Span>) -> Result<()> {
    if (scope.concurrent_depth > 0 || scope.optional_arm)
        && let Some(span) = write
    {
        return Err(error(
            "E0407",
            span,
            "step hook memory writes are forbidden inside concurrent or optional arms",
        ));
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
                            h.memory.name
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
                            format!(
                                "conflicting memory access to `{}` across hooks",
                                a.memory.name
                            ),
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
        let (scope_kind, scope_trust, scope_json) = self.resolve_memory_scope(scope, scope_expr)?;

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
                identity: MemoryIdentity {
                    scope: scope_kind,
                    name: name.kind.into(),
                },
                kind,
                scope: scope_kind,
                scope_trust,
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

        let result_trust = binding.min_trust.meet(binding.scope_trust).meet(scope.pc);
        match (&binding.kind, operation) {
            (
                MemoryKind::KeyValue {
                    key: key_ty,
                    value: val_ty,
                },
                "get",
            ) => {
                only(&props, &["key"])?;
                check_read_not_after_write_in_barrier(scope, &binding.identity, span)?;
                let key =
                    self.expected_expr(scope, required(&props, "key", span, "E0201")?, key_ty)?;
                scope.memory_accesses.push(MemoryAccess {
                    memory: binding.identity.clone(),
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
                let read_trust = result_trust.meet(key.trust);
                let mut fields = BTreeMap::new();
                fields.insert(
                    "found".into(),
                    Value::new(Type::scalar("Bool"), read_trust, Json::Null),
                );
                fields.insert(
                    "value".into(),
                    Value::new(
                        Type::Optional(Box::new(val_ty.clone())),
                        read_trust,
                        Json::Null,
                    ),
                );
                fields.insert(
                    "version".into(),
                    Value::new(Type::scalar("Int"), read_trust, Json::Null),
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
                let write_trust = binding
                    .scope_trust
                    .meet(key.trust)
                    .meet(value.trust)
                    .meet(scope.pc);
                if !write_trust.satisfies(binding.min_trust) {
                    return Err(error(
                        "E0401",
                        span,
                        "memory write inputs do not satisfy min_trust",
                    ));
                }
                let disjoint_key = is_disjoint_kv_key(binding.scope, &key, scope.concurrent_depth);
                if scope.concurrent_depth > 0 && !disjoint_key {
                    let detail = match binding.scope {
                        MemoryScopeKind::Run => {
                            "concurrent KeyValue.put on `scope: run` requires a disjoint `frame_key()`-prefixed key"
                        }
                        MemoryScopeKind::Entity => {
                            "concurrent KeyValue.put on `scope: entity(...)` requires a disjoint `(run.id, frame_key(), ...)` key"
                        }
                    };
                    return Err(error("E0407", key_expr.span, detail));
                }
                scope.memory_accesses.push(MemoryAccess {
                    memory: binding.identity.clone(),
                    kind: MemoryAccessKind::KvBlindPut { disjoint_key },
                    span,
                });
                let put_trust = result_trust.meet(key.trust).meet(value.trust);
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
                        Value::new(Type::scalar("Bool"), put_trust, Json::Null),
                    );
                } else {
                    fields.insert(
                        "version".into(),
                        Value::new(Type::scalar("Int"), put_trust, Json::Null),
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
                if scope.deferred_outbox || scope.concurrent_depth > 0 {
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
                let write_trust = binding
                    .scope_trust
                    .meet(idem.trust)
                    .meet(key.trust)
                    .meet(expected_version.trust)
                    .meet(value.trust)
                    .meet(scope.pc);
                if !write_trust.satisfies(binding.min_trust) {
                    return Err(error(
                        "E0401",
                        span,
                        "memory cas_put inputs do not satisfy min_trust",
                    ));
                }
                scope.memory_accesses.push(MemoryAccess {
                    memory: binding.identity.clone(),
                    kind: MemoryAccessKind::KvCasPut,
                    span,
                });
                let cas_trust = result_trust
                    .meet(idem.trust)
                    .meet(key.trust)
                    .meet(expected_version.trust)
                    .meet(value.trust);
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
                    Value::new(Type::scalar("Bool"), cas_trust, Json::Null),
                );
                fields.insert(
                    "version".into(),
                    Value::new(Type::scalar("Int"), cas_trust, Json::Null),
                );
                Ok((Value::record(fields).reference(path), bound))
            }
            (MemoryKind::EventLog { item: item_ty }, "recent") => {
                only(&props, &["limit"])?;
                check_read_not_after_write_in_barrier(scope, &binding.identity, span)?;
                let limit = self.expected_expr(
                    scope,
                    required(&props, "limit", span, "E0201")?,
                    &Type::scalar("Int"),
                )?;
                scope.memory_accesses.push(MemoryAccess {
                    memory: binding.identity.clone(),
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
                let read_trust = result_trust.meet(limit.trust);
                let mut fields = BTreeMap::new();
                fields.insert(
                    "entries".into(),
                    Value::new(Type::list(item_ty.clone()), read_trust, Json::Null),
                );
                fields.insert(
                    "summary".into(),
                    Value::new(Type::scalar("Text"), read_trust, Json::Null),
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
                let write_trust = binding
                    .scope_trust
                    .meet(idem.trust)
                    .meet(entry.trust)
                    .meet(scope.pc);
                if !write_trust.satisfies(binding.min_trust) {
                    return Err(error(
                        "E0401",
                        span,
                        "memory event_log append inputs do not satisfy min_trust",
                    ));
                }
                scope.memory_accesses.push(MemoryAccess {
                    memory: binding.identity.clone(),
                    kind: MemoryAccessKind::EventLogAppend,
                    span,
                });
                let append_trust = result_trust.meet(idem.trust).meet(entry.trust);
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
                        Value::new(Type::scalar("EntryHandle"), append_trust, Json::Null),
                    );
                } else {
                    fields.insert(
                        "seq".into(),
                        Value::new(Type::scalar("Int"), append_trust, Json::Null),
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
    ) -> Result<(MemoryScopeKind, Trust, Json)> {
        if let ExpressionKind::Name(name) = &expr.kind
            && name.kind == "run"
        {
            return Ok((MemoryScopeKind::Run, Trust::Top, json!({"kind": "run"})));
        }
        if let ExpressionKind::Postfix { base, suffixes } = &expr.kind
            && matches!(&base.kind, ExpressionKind::Name(name) if name.kind == "entity")
            && let [suffix] = suffixes.as_slice()
            && let Postfix::Call(args) = &suffix.kind
            && let [arg] = args.as_slice()
            && let ArgumentKind::Positional(key_expr) = &arg.kind
        {
            let org_ns = scope
                .values
                .get("policy")
                .and_then(|policy| policy.fields.get("org_ns"));
            let org_ns_trust = match org_ns {
                Some(field) if field.ty == Type::scalar("Text") => field.trust,
                Some(_) => {
                    return Err(error(
                        "E0201",
                        expr.span,
                        "entity memory scope requires `policy.org_ns` to have type `Text`",
                    ));
                }
                None => {
                    return Err(error(
                        "E0201",
                        expr.span,
                        "entity memory scope requires declaring `policy { org_ns: Text }`",
                    ));
                }
            };
            let (scope_trust, key_value) = match &key_expr.kind {
                ExpressionKind::Tuple(items) => {
                    if items.is_empty() {
                        return Err(error(
                            "E0201",
                            key_expr.span,
                            "entity memory scope tuple cannot be empty",
                        ));
                    }
                    let mut expressions = Vec::with_capacity(items.len());
                    let mut scope_trust = org_ns_trust;
                    for item in items {
                        let value = self.expr(scope, item)?;
                        check_entity_scope_part(&value, scope.pc, item.span)?;
                        scope_trust = scope_trust.meet(value.trust);
                        expressions.push(value.expression);
                    }
                    (scope_trust, json!({"tuple": expressions}))
                }
                _ => {
                    let value = self.expr(scope, key_expr)?;
                    check_entity_scope_part(&value, scope.pc, key_expr.span)?;
                    (org_ns_trust.meet(value.trust), value.expression)
                }
            };
            return Ok((
                MemoryScopeKind::Entity,
                scope_trust,
                json!({
                    "kind": "entity",
                    "tenant": {"ref": "policy.org_ns"},
                    "key": key_value,
                }),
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

/// Statically verifies whether a `KeyValue.put` key is provably disjoint across
/// concurrent arms/iterations using arm-scoped `frame_key()` provenance:
/// - `scope: run`: `frame_key()` or `(frame_key(), ...)` bound at or inside the current concurrent scope
/// - `scope: entity(...)`: explicit composite `(run.id, frame_key(), ...)` bound at or inside the current concurrent scope
fn is_disjoint_kv_key(scope: MemoryScopeKind, key: &Value, concurrent_depth: usize) -> bool {
    match (scope, key.key_provenance) {
        (
            MemoryScopeKind::Run,
            KeyProvenance::FrameKey {
                concurrent_depth: key_depth,
            }
            | KeyProvenance::RunDisjoint {
                concurrent_depth: key_depth,
            },
        ) => key_depth >= concurrent_depth,
        (
            MemoryScopeKind::Entity,
            KeyProvenance::EntityDisjoint {
                concurrent_depth: key_depth,
            },
        ) => key_depth >= concurrent_depth,
        _ => false,
    }
}
