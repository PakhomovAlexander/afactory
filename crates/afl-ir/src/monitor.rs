//! Static verification and lowering of two-phase `monitor` statements (`MonitorEpoch`).

use std::collections::{BTreeMap, BTreeSet};

use afl_lang::{Span, ast::*};
use serde_json::{Value as Json, json};

use crate::authority::list;
use crate::catalog;
use crate::compiler::{Compiler, Props, duration, integer, only, properties, required};
use crate::control::join;
use crate::model::{Bound, Scope};
use crate::steps::{TIMING, Timing, named};
use crate::{Result, Trust, Type, Value, error};

struct LoweredWatch {
    id: String,
    args: BTreeMap<String, Value>,
    timing: Timing,
    bound: Bound,
    result: Value,
}

impl<'s> Compiler<'s> {
    pub(crate) fn monitor(
        &mut self,
        scope: &mut Scope,
        path: &str,
        monitor: &'s Monitor<'s>,
        span: Span,
    ) -> Result<Bound> {
        if path.split('/').count() > 128 {
            return Err(error("E0301", span, "structural path is too deep"));
        }
        if scope.restrict_decisions {
            return Err(error(
                "E0701",
                span,
                "monitor is forbidden inside cleanup or hook blocks",
            ));
        }

        let props = properties(&monitor.properties)?;
        only(
            &props,
            &[
                "watch",
                "mode",
                "every",
                "max_events",
                "max_polls",
                "until",
                "on_exhaust",
                "timeout",
                "retries",
                "retry_backoff",
                "cancel_grace",
            ],
        )?;

        let mode_expr = required(&props, "mode", span, "E0201")?;
        let mode = match &mode_expr.kind {
            ExpressionKind::Name(name) if matches!(name.kind, "on_diff" | "on_tick") => name.kind,
            _ => {
                return Err(error(
                    "E0201",
                    mode_expr.span,
                    "monitor mode must be `on_diff` or `on_tick`",
                ));
            }
        };

        let every_ms = duration(required(&props, "every", span, "E0702")?)?;

        let max_events_expr = required(&props, "max_events", span, "E0701")?;
        let (max_events, max_events_upper) = self.counter(scope, max_events_expr)?;
        if max_events_upper == 0 {
            return Err(error(
                "E0701",
                max_events_expr.span,
                "monitor max_events must be at least 1",
            ));
        }

        let (max_polls, max_polls_upper) = if mode == "on_diff" {
            let max_polls_expr = props.get("max_polls").copied().ok_or_else(|| {
                error(
                    "E0701",
                    span,
                    "monitor with mode: on_diff requires finite max_polls >= 1",
                )
            })?;
            let (value, upper) = self.counter(scope, max_polls_expr)?;
            if upper == 0 {
                return Err(error(
                    "E0701",
                    max_polls_expr.span,
                    "monitor max_polls must be at least 1",
                ));
            }
            if let Some((min, _)) = value.range
                && min < 1
            {
                return Err(error(
                    "E0701",
                    max_polls_expr.span,
                    "monitor max_polls lower bound must be at least 1",
                ));
            }
            (Some(value), Some(upper))
        } else if let Some(max_polls_expr) = props.get("max_polls").copied() {
            let (value, upper) = self.counter(scope, max_polls_expr)?;
            if upper == 0 {
                return Err(error(
                    "E0701",
                    max_polls_expr.span,
                    "monitor max_polls must be at least 1",
                ));
            }
            (Some(value), Some(upper))
        } else {
            (None, None)
        };

        let watch_expr = required(&props, "watch", span, "E0201")?;
        let LoweredWatch {
            id: watch_id,
            args: watch_args,
            timing: watch_timing,
            bound: watch_bound,
            result: watch_result,
        } = self.lower_monitor_watch(scope, &props, watch_expr)?;

        let (exhaust_action, exhaust_reason) = if let Some(exhaust_expr) = props.get("on_exhaust") {
            match &exhaust_expr.kind {
                ExpressionKind::Failure(failure) => {
                    let action = match failure.kind.action {
                        FailureAction::Cancel => "cancel",
                        FailureAction::Escalate => "escalate",
                    };
                    let reason = self.expected_expr(
                        &mut scope.clone(),
                        &failure.kind.reason,
                        &Type::scalar("Text"),
                    )?;
                    (action, reason.expression)
                }
                _ => {
                    return Err(error(
                        "E0301",
                        exhaust_expr.span,
                        "monitor on_exhaust must be cancel(...) or escalate(...)",
                    ));
                }
            }
        } else {
            ("escalate", json!({"literal": "monitor_exhausted"}))
        };

        let event_binding = join(path, "$event");
        let event_param = monitor.handler.as_ref().map_or("ev", |h| h.kind.event.kind);
        let event_value = watch_result.clone().reference(&event_binding);

        let (until_expr_json, until_uses_event) = if let Some(until_expr) = props.get("until") {
            let mut until_scope = scope.clone();
            until_scope
                .values
                .insert(event_param.into(), event_value.clone());
            let checked =
                self.expected_expr(&mut until_scope, until_expr, &Type::scalar("Bool"))?;
            let uses_event = expr_references_binding(&checked.expression, &event_binding);
            (Some(checked.expression), uses_event)
        } else {
            (None, false)
        };

        let handler_path = monitor.handler.as_ref().map(|_| join(path, "on_event"));
        let mut nested = scope.clone();
        // Parse optional scoped grant block.
        let grant_json = if let Some(grant_node) = &monitor.grant {
            let grant = &grant_node.kind;
            let gprops = properties(&grant.properties)?;
            only(
                &gprops,
                &["authority", "scope", "targets", "max_sends", "expires"],
            )?;
            let authority_expr = required(&gprops, "authority", grant_node.span, "E0406")?;
            let authority = self.owner_group(scope, authority_expr)?;
            if self
                .owners
                .is_some_and(|owners| !owners.contains_key(&authority))
            {
                return Err(error(
                    "E0406",
                    authority_expr.span,
                    "unknown grant authority group",
                ));
            }
            let scope_expr = required(&gprops, "scope", grant_node.span, "E0506")?;
            let ExpressionKind::Record(scope_fields) = &scope_expr.kind else {
                return Err(error(
                    "E0506",
                    scope_expr.span,
                    "grant scope must be a record",
                ));
            };
            let mut scope_types = BTreeMap::new();
            let mut scope_values = BTreeMap::new();
            for field in scope_fields {
                let val = self.expr(scope, &field.kind.value)?;
                if !val.ty.bindable() {
                    return Err(error(
                        "E0506",
                        field.span,
                        "grant scope field must be bindable",
                    ));
                }
                if !val.trust.meet(scope.pc).satisfies(Trust::VerifiedOp) {
                    return Err(error(
                        "E0401",
                        field.kind.value.span,
                        "grant scope field requires VerifiedOp data and control",
                    ));
                }
                scope_types.insert(field.kind.name.kind.to_owned(), val.ty.clone());
                scope_values.insert(field.kind.name.kind.to_owned(), val);
            }
            let targets_expr = required(&gprops, "targets", grant_node.span, "E0406")?;
            let mut targets = BTreeSet::new();
            for item in list(Some(targets_expr), targets_expr.span, "E0406")? {
                let ExpressionKind::Operation(target_op) = &item.kind else {
                    return Err(error(
                        "E0406",
                        item.span,
                        "grant target must be a versioned operation",
                    ));
                };
                let (pkg, name, ver) = self.operation_ref(target_op)?;
                if crate::catalog::operation(pkg, &name, &ver).is_none() {
                    return Err(error("E0201", item.span, "unknown grant target operation"));
                }
                targets.insert(format!("{pkg}.{name}@{ver}"));
            }
            if targets.is_empty() {
                return Err(error(
                    "E0406",
                    targets_expr.span,
                    "grant must authorize at least one target operation",
                ));
            }
            let max_sends_expr = required(&gprops, "max_sends", grant_node.span, "E0701")?;
            let max_sends = integer(max_sends_expr)
                .filter(|n| *n > 0)
                .ok_or_else(|| error("E0701", max_sends_expr.span, "max_sends must be positive"))?;
            let expires_ms = duration(required(&gprops, "expires", grant_node.span, "E0702")?)?;
            let grant_path = join(path, grant.name.kind);
            nested.grants.insert(
                grant_path.clone(),
                crate::grant::GrantBinding {
                    targets: targets.iter().cloned().collect(),
                    scope_types,
                },
            );
            let mut handle = Value::new(Type::Grant, Trust::VerifiedOp, json!({"ref": grant_path}));
            handle.grant = Some(grant_path);
            nested.values.insert(grant.name.kind.to_owned(), handle);
            json!({
                "name": grant.name.kind,
                "authority": authority,
                "scope": scope_values,
                "targets": targets,
                "max_sends": max_sends,
                "expires_ms": expires_ms,
            })
        } else {
            Json::Null
        };

        let mut operands = json!({
            "name": monitor.name.kind,
            "mode": mode,
            "every_ms": every_ms,
            "max_events": max_events,
            "max_events_upper": max_events_upper,
            "max_polls": max_polls,
            "max_polls_upper": max_polls_upper,
            "watch": {
                "operation": watch_id,
                "arguments": watch_args,
                "timing": watch_timing,
                "return_type": watch_result.ty,
            },
            "event_binding": event_binding,
            "handler_path": handler_path,
            "until": until_expr_json,
            "until_uses_event": until_uses_event,
            "on_exhaust": {
                "action": exhaust_action,
                "reason": exhaust_reason,
            },
        });
        if !grant_json.is_null() {
            operands["grant"] = grant_json;
        }
        self.emit(path, "monitor", operands, span)?;

        let handler_bound = if let Some(handler) = &monitor.handler {
            nested.loop_depth += 1;
            nested.pc = scope.pc.meet(watch_result.trust);
            nested.back_edge = None;
            nested.memory_accesses.clear();
            nested.hook_accesses.clear();
            nested.values.insert(event_param.into(), event_value);
            let (_, cost, _) = self.block(
                &mut nested,
                handler_path.as_deref().unwrap(),
                &handler.kind.body,
            )?;
            if scope.concurrent_depth > 0 {
                crate::memory::check_read_after_write_in_barrier(
                    &scope.memory_accesses,
                    &nested.memory_accesses,
                )?;
                if max_events_upper > 1 {
                    crate::memory::check_read_after_write_in_barrier(
                        &nested.memory_accesses,
                        &nested.memory_accesses,
                    )?;
                }
            }
            scope.memory_accesses.extend(nested.memory_accesses);
            scope.hook_accesses.extend(nested.hook_accesses);
            scope.depend_on(nested.pc);
            cost
        } else {
            scope.depend_on(watch_result.trust);
            Bound::default()
        };

        monitor_bound(
            mode,
            every_ms,
            max_events_upper,
            max_polls_upper,
            watch_bound,
            handler_bound,
            span,
        )
    }

    fn lower_monitor_watch(
        &mut self,
        scope: &mut Scope,
        monitor_props: &Props<'s>,
        watch_expr: &'s Expression<'s>,
    ) -> Result<LoweredWatch> {
        let ExpressionKind::Postfix { base, suffixes } = &watch_expr.kind else {
            return Err(error(
                "E0201",
                watch_expr.span,
                "monitor watch must be a versioned operation call",
            ));
        };
        let ExpressionKind::Operation(op_ref) = &base.kind else {
            return Err(error(
                "E0201",
                base.span,
                "monitor watch must target a versioned package operation",
            ));
        };
        let [suffix] = suffixes.as_slice() else {
            return Err(error(
                "E0201",
                watch_expr.span,
                "monitor watch must be a direct operation call",
            ));
        };
        let Postfix::Call(call_args) = &suffix.kind else {
            return Err(error(
                "E0201",
                suffix.span,
                "monitor watch must invoke the target operation",
            ));
        };

        let (package, name, version) = self.operation_ref(op_ref)?;
        let package = package.to_owned();
        let op = catalog::operation(&package, &name, &version)
            .ok_or_else(|| error("E0201", base.span, "unknown monitor watch operation"))?;
        if !op.monitor_watch {
            return Err(error(
                "E0401",
                watch_expr.span,
                "monitor watch operation must be a read-only observation",
            ));
        }

        let id = format!("{package}.{name}@{version}");
        let mut call_props = named(call_args)?;
        let mut timing = self.defaults.get(&package).cloned().unwrap_or_default();
        for key in TIMING {
            if let Some(value) = monitor_props.get(key) {
                timing.insert(key, value);
            }
            if let Some(value) = call_props.remove(key) {
                timing.insert(key, value);
            }
        }
        let allowed = op.args.iter().map(|(key, _)| *key).collect::<Vec<_>>();
        only(&call_props, &allowed)?;

        let mut args = BTreeMap::new();
        for &(key, kind) in op.args {
            let value = match call_props.get(key) {
                None if op.optional.contains(&key) => continue,
                None => {
                    return Err(error(
                        "E0201",
                        watch_expr.span,
                        format!("missing business argument `{key}` for {id}"),
                    ));
                }
                Some(expr) => self.expected_expr(scope, expr, &catalog::ty(kind))?,
            };
            if !value.ty.bindable() {
                return Err(error(
                    "E0506",
                    watch_expr.span,
                    "unsupported business argument type",
                ));
            }
            args.insert(key.into(), value);
        }

        if let (true, Some(repo)) = (op.observation, args.get("repo"))
            && !repo.trust.meet(scope.pc).satisfies(Trust::VerifiedOp)
            && repo.within.as_deref() != Some("policy.allowed_repos")
        {
            return Err(error(
                "E0401",
                watch_expr.span,
                "credentialed repo requires VerifiedOp or within policy.allowed_repos",
            ));
        }

        let watch_timing = Timing::new(&timing, watch_expr.span, false, true, false)?;
        let watch_bound = watch_timing.bound(watch_expr.span, false)?;

        let arg_trust = args
            .values()
            .fold(Trust::Top, |trust, value| trust.meet(value.trust));
        let mut fields = BTreeMap::new();
        for &(field_name, field_kind) in op.fields {
            let trust = if op.verified_fields.contains(&field_name) {
                Trust::VerifiedOp.meet(scope.pc)
            } else if op.observation {
                Trust::Untrusted
            } else {
                op.completion.meet(arg_trust).meet(scope.pc)
            };
            fields.insert(
                field_name.into(),
                Value::new(catalog::ty(field_kind), trust, Json::Null),
            );
        }
        let mut result = Value::record(fields);
        if op.fields.is_empty() {
            result.trust = op.completion.meet(scope.pc);
        }

        Ok(LoweredWatch {
            id,
            args,
            timing: watch_timing,
            bound: watch_bound,
            result,
        })
    }
}

fn monitor_bound(
    mode: &str,
    every_ms: u64,
    max_events: u64,
    max_polls: Option<u64>,
    watch_bound: Bound,
    handler_bound: Bound,
    span: Span,
) -> Result<Bound> {
    let overflow = || error("E0701", span, "monitor resource bound overflow");
    let phase2_active = handler_bound
        .active_ms
        .checked_mul(max_events)
        .ok_or_else(overflow)?;
    let phase2_wait = handler_bound
        .wait_ms
        .checked_mul(max_events)
        .ok_or_else(overflow)?;
    let agent_attempts = handler_bound
        .agent_attempts
        .checked_mul(max_events)
        .ok_or_else(overflow)?;
    let handler_steps = handler_bound
        .steps
        .checked_mul(max_events)
        .ok_or_else(overflow)?;

    let (phase1_polls, poll_wait) = if mode == "on_diff" {
        let polls = max_polls.expect("on_diff requires max_polls");
        let phase1_polls = polls.checked_add(1).ok_or_else(overflow)?;
        let poll_wait = polls.checked_mul(every_ms).ok_or_else(overflow)?;
        (phase1_polls, poll_wait)
    } else {
        let poll_wait = max_events.checked_mul(every_ms).ok_or_else(overflow)?;
        (max_events, poll_wait)
    };

    let phase1_active = watch_bound
        .active_ms
        .checked_mul(phase1_polls)
        .ok_or_else(overflow)?;
    let active_ms = phase1_active
        .checked_add(phase2_active)
        .ok_or_else(overflow)?;
    let wait_ms = poll_wait.checked_add(phase2_wait).ok_or_else(overflow)?;
    let steps = 1u64
        .checked_add(phase1_polls)
        .and_then(|s| s.checked_add(handler_steps))
        .ok_or_else(overflow)?;

    Ok(Bound {
        active_ms,
        wait_ms,
        agent_attempts,
        steps,
    })
}

fn expr_references_binding(value: &Json, binding_prefix: &str) -> bool {
    match value {
        Json::Object(map) => {
            if let Some(reference) = map.get("ref").and_then(Json::as_str)
                && (reference == binding_prefix
                    || reference
                        .strip_prefix(binding_prefix)
                        .is_some_and(|rest| rest.starts_with('.')))
            {
                return true;
            }
            map.values()
                .any(|child| expr_references_binding(child, binding_prefix))
        }
        Json::Array(items) => items
            .iter()
            .any(|child| expr_references_binding(child, binding_prefix)),
        _ => false,
    }
}
