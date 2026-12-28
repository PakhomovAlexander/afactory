use std::collections::{BTreeMap, BTreeSet};

use afl_lang::{Span, ast::*};
use serde_json::{Value as Json, json};

use crate::compiler::{
    Compiler, check_range, duration, expect, integer, only, properties, required, string,
    type_range, within,
};
use crate::expression::{literal_value, unify};
use crate::model::{Bound, Edge, Scope};
use crate::{Result, Trust, Type, Value, error};

pub(crate) fn join(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.into()
    } else {
        format!("{prefix}/{name}")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExitMode {
    Statement,
    Value,
    Revise,
}

#[derive(Clone)]
pub(crate) struct StepHook<'s> {
    pub(crate) path: String,
    event: &'s str,
    target: Option<&'s str>,
    write: Option<Span>,
    continuation: Option<Trust>,
}

#[derive(Clone)]
pub(crate) struct ForwardExhaustScope<'s> {
    parent: String,
    later: &'s [Statement<'s>],
}

impl<'s> Compiler<'s> {
    pub(crate) fn edge(&mut self, from: &str, to: &str) {
        self.edges.push(Edge {
            from: from.into(),
            to: to.into(),
        });
    }

    pub(crate) fn statements(
        &mut self,
        scope: &mut Scope,
        prefix: &str,
        statements: &'s [Statement<'s>],
    ) -> Result<Bound> {
        let forward_count = self.forward_exhaust_scopes.len();
        let result = self.compile_statements(scope, prefix, statements);
        self.forward_exhaust_scopes.truncate(forward_count);
        result
    }

    fn compile_statements(
        &mut self,
        scope: &mut Scope,
        prefix: &str,
        statements: &'s [Statement<'s>],
    ) -> Result<Bound> {
        let hook_count = self.step_hooks.len();
        let forward_count = self.forward_exhaust_scopes.len();
        let last_exhaust_hook = statements.iter().rposition(|stmt| {
            matches!(&stmt.kind, StatementKind::Hook { event, .. } if event.kind == "on_exhaust")
        });
        let mut bound = Bound::default();
        let mut previous: Option<String> = None;
        for (index, stmt) in statements.iter().enumerate() {
            self.forward_exhaust_scopes.truncate(forward_count);
            if last_exhaust_hook.is_some_and(|last| index < last) {
                self.forward_exhaust_scopes.push(ForwardExhaustScope {
                    parent: prefix.into(),
                    later: &statements[index + 1..],
                });
            }
            let path = join(prefix, &format!("${index}"));
            let (entry, exit, cost) = match &stmt.kind {
                StatementKind::Let { name, ty, value } => {
                    let value = if let Some(ty) = ty {
                        let range = type_range(ty)?;
                        let ty = self.resolve_type(ty)?;
                        let mut checked = self.expected_expr(scope, value, &ty)?;
                        check_range(&checked, range, value.span)?;
                        checked.range = range.or(checked.range);
                        checked
                    } else {
                        self.expr(scope, value)?
                    };
                    if !value.ty.bindable() {
                        return Err(error(
                            "E0501",
                            stmt.span,
                            "let cannot copy a receipt or authority handle",
                        ));
                    }
                    if value.escaped_entry_handle {
                        return Err(error(
                            "E0407",
                            stmt.span,
                            "arm-local EntryHandle cannot escape its concurrent arm",
                        ));
                    }
                    let path = join(prefix, name.kind);
                    self.emit(&path, "let", json!(value), stmt.span)?;
                    let value = under_pc(value, scope.pc).reference(&path);
                    bind(scope, name, value)?;
                    (path.clone(), path, Bound::default())
                }
                StatementKind::Step { name, step } => {
                    let path = join(prefix, name.kind);
                    let (value, cost) = self.step_with_hooks(scope, &path, step)?;
                    bind(scope, name, value)?;
                    let approval = format!("{path}/approval");
                    let entry = if self.spans.contains_key(&approval) {
                        approval
                    } else {
                        path.clone()
                    };
                    (entry, path, cost)
                }
                StatementKind::Context { name, properties } => {
                    let path = join(prefix, name.kind);
                    let value = self.context(scope, &path, properties, stmt.span)?;
                    bind(scope, name, value)?;
                    (path.clone(), path, Bound::default())
                }
                StatementKind::Memory {
                    name,
                    ty,
                    properties,
                } => {
                    let path = join(prefix, name.kind);
                    self.memory_decl(scope, &path, name, ty, properties, stmt.span)?;
                    (path.clone(), path, Bound::default())
                }
                StatementKind::Monitor(monitor) => {
                    let path = join(prefix, monitor.name.kind);
                    let cost = self.monitor(scope, &path, monitor, stmt.span)?;
                    self.apply_exhaust_hooks(scope, &path)?;
                    (path.clone(), path, cost)
                }
                StatementKind::Agent(agent) => {
                    self.register_agent(agent, prefix)?;
                    self.agent_properties(agent)?;
                    continue;
                }
                StatementKind::Require { condition, failure } => {
                    let value = self.expected_expr(scope, condition, &Type::scalar("Bool"))?;
                    self.prove_choice(scope, condition)?;
                    let mut failed = scope.clone();
                    failed.pc = failed.pc.meet(value.trust);
                    let reason = self.expected_expr(
                        &mut failed,
                        &failure.kind.reason,
                        &Type::scalar("Text"),
                    )?;
                    scope.depend_on(value.trust);
                    let action = match failure.kind.action {
                        FailureAction::Cancel => "cancel",
                        FailureAction::Escalate => "escalate",
                    };
                    self.emit(&path, "require", json!({"condition": value.expression, "failure": {"action": action, "reason": reason.expression}}), stmt.span)?;
                    (path.clone(), path, Bound::default())
                }
                StatementKind::Escalate(reason) => {
                    let reason = self.expected_expr(scope, reason, &Type::scalar("Text"))?;
                    self.emit(&path, "escalate", json!(reason), stmt.span)?;
                    scope.depend_on(reason.trust);
                    (path.clone(), path, Bound::default())
                }
                StatementKind::Dispatch(dispatch) => {
                    let (_, bound) = self.dispatch(
                        scope,
                        &path,
                        dispatch,
                        stmt.span,
                        ExitMode::Statement,
                        None,
                    )?;
                    (path.clone(), path, bound)
                }
                StatementKind::Cleanup {
                    properties: props,
                    body,
                } => {
                    if scope.loop_depth != 0 || !self.stack.is_empty() {
                        return Err(error(
                            "E0301",
                            stmt.span,
                            "cleanup is only supported in the workflow root and in its branch, match or parallel blocks",
                        ));
                    }
                    let props = properties(props)?;
                    only(&props, &["on"])?;
                    let on = required(&props, "on", stmt.span, "E0301")?;
                    if !matches!(&on.kind, ExpressionKind::Name(name) if name.kind == "always") {
                        return Err(error(
                            "E0301",
                            on.span,
                            "only cleanup(on: always) is supported",
                        ));
                    }
                    let mut nested = scope.clone();
                    nested.pc = Trust::Untrusted;
                    nested.restrict_decisions = true;
                    nested.deferred_outbox = false;
                    nested.loop_depth += 1;
                    nested.memory_accesses.clear();
                    nested.hook_accesses.clear();
                    self.emit(&path, "cleanup", json!({"on": "always"}), stmt.span)?;
                    let (_, cost, _) = self.detached_block(&mut nested, &path, body)?;
                    bound = bound.add(cost, stmt.span)?;
                    continue;
                }
                StatementKind::Obligation {
                    name,
                    properties: props,
                    body,
                } => {
                    let props = properties(props)?;
                    only(&props, &["on"])?;
                    let on = required(&props, "on", stmt.span, "E0301")?;
                    let on_mode = match &on.kind {
                        ExpressionKind::Name(mode)
                            if matches!(mode.kind, "always" | "cancel" | "escalate" | "error") =>
                        {
                            mode.kind
                        }
                        _ => {
                            return Err(error(
                                "E0301",
                                on.span,
                                "obligation `on` must be always, cancel, escalate, or error",
                            ));
                        }
                    };
                    let mut nested = scope.clone();
                    nested.pc = Trust::Untrusted;
                    nested.restrict_decisions = true;
                    nested.deferred_outbox = false;
                    nested.loop_depth += 1;
                    nested.memory_accesses.clear();
                    nested.hook_accesses.clear();
                    let path = join(prefix, name.kind);
                    self.emit(
                        &path,
                        "obligation",
                        json!({"name": name.kind, "on": on_mode}),
                        stmt.span,
                    )?;
                    let (_, cost, _) = self.detached_block(&mut nested, &path, body)?;
                    scope.obligations.insert(name.kind.to_owned());
                    bound = bound.add(cost, stmt.span)?;
                    continue;
                }
                StatementKind::Hook {
                    name,
                    event,
                    filter,
                    workflow,
                    body,
                } => {
                    let mut nested = hook_scope(scope);
                    // Save the compiler state for a separate continuation analysis.
                    let continuation_check = matches!(
                        event.kind,
                        "on_step_start" | "on_step_complete" | "on_exhaust"
                    )
                    .then(|| (self.clone(), nested.clone()));
                    let mut target = None;
                    let mut predicate = Json::Null;
                    match filter {
                        Some(HookFilter::Properties(props))
                            if event.kind != "on_budget_threshold" =>
                        {
                            let props = properties(props)?;
                            only(&props, &["target"])?;
                            let value = required(&props, "target", stmt.span, "E0301")?;
                            let ExpressionKind::Name(name) = &value.kind else {
                                return Err(error(
                                    "E0301",
                                    value.span,
                                    "hook target must be a name",
                                ));
                            };
                            target = Some(name.kind);
                        }
                        Some(HookFilter::Properties(_)) => {
                            return Err(error(
                                "E0301",
                                event.span,
                                "budget hook filter must be a Boolean expression",
                            ));
                        }
                        Some(HookFilter::Expression(expr)) => {
                            if event.kind == "on_budget_threshold" {
                                nested.values.insert(
                                    "percent".into(),
                                    Value::new(Type::scalar("Int"), Trust::Untrusted, Json::Null)
                                        .reference("$hook_percent"),
                                );
                            }
                            predicate = self
                                .expected_expr(&mut nested, expr, &Type::scalar("Bool"))?
                                .expression;
                        }
                        None => {}
                    }
                    let path = join(prefix, name.kind);
                    let mut operands =
                        json!({"event": event.kind, "target": target, "workflow": workflow.kind});
                    if !predicate.is_null() {
                        operands["filter"] = predicate;
                    }
                    self.emit(&path, "hook", operands, stmt.span)?;
                    if event.kind == "on_drain" {
                        nested.deferred_outbox = false;
                    }
                    let (_, cost, exits) = self.hook_block(&mut nested, &path, body)?;
                    if !self.in_hook
                        && matches!(
                            event.kind,
                            "on_step_start"
                                | "on_step_complete"
                                | "on_error"
                                | "on_exhaust"
                                | "on_timeout"
                                | "on_decision_requested"
                        )
                    {
                        let continuation = if (nested.dependent_continuation || exits)
                            && let Some((mut compiler, mut control)) = continuation_check
                        {
                            control.pc = Trust::Top;
                            let filter_trust = if let Some(HookFilter::Expression(expr)) = filter {
                                compiler
                                    .expected_expr(&mut control, expr, &Type::scalar("Bool"))?
                                    .trust
                            } else {
                                Trust::Top
                            };
                            if event.kind == "on_exhaust"
                                && !compiler.has_guard(&control, &path, body)
                            {
                                None
                            } else {
                                compiler.hook_block(&mut control, &path, body)?;
                                Some(control.pc.meet(filter_trust))
                            }
                        } else {
                            None
                        };
                        self.step_hooks.push(StepHook {
                            path: path.clone(),
                            event: event.kind,
                            target,
                            write: crate::memory::hook_write(&nested.memory_accesses),
                            continuation,
                        });
                    }
                    self.hook_bounds.insert(path, cost);
                    if !self.in_hook {
                        scope.hook_accesses.push(nested.memory_accesses);
                        scope.hook_accesses.extend(nested.hook_accesses);
                    }
                    continue;
                }
            };
            if let Some(previous) = previous {
                self.edge(&previous, &entry);
            }
            previous = Some(exit);
            bound = bound.add(cost, stmt.span)?;
        }
        self.step_hooks.truncate(hook_count);
        crate::memory::check_hook_accesses(&scope.memory_accesses, &scope.hook_accesses)?;
        Ok(bound)
    }

    fn detached_block(
        &mut self,
        scope: &mut Scope,
        path: &str,
        body: &'s Block<'s>,
    ) -> Result<(Option<Value>, Bound, bool)> {
        let hooks = std::mem::take(&mut self.step_hooks);
        let forward = std::mem::take(&mut self.forward_exhaust_scopes);
        let result = self.block(scope, path, body);
        self.step_hooks = hooks;
        self.forward_exhaust_scopes = forward;
        result
    }

    fn hook_block(
        &mut self,
        scope: &mut Scope,
        path: &str,
        body: &'s Block<'s>,
    ) -> Result<(Option<Value>, Bound, bool)> {
        let in_hook = std::mem::replace(&mut self.in_hook, true);
        let result = self.detached_block(scope, path, body);
        self.in_hook = in_hook;
        result
    }

    fn apply_exhaust_hooks(&self, scope: &mut Scope, path: &str) -> Result<()> {
        if self.in_hook {
            return Ok(());
        }
        let Some(op) = self.opcodes.iter().find(|op| op.path == path) else {
            return Ok(());
        };
        let continues = op.operands["on_exhaust"] == "emit_state"
            || op.operands["on_exhaust"]["action"] == "emit_state";
        let check_writes = op.op == "revise" && (scope.concurrent_depth > 0 || scope.optional_arm);
        if !continues && !check_writes {
            return Ok(());
        }
        let (parent, target) = path.rsplit_once('/').unwrap_or(("", path));
        for hook in self.step_hooks.iter().filter(|hook| {
            hook.event == "on_exhaust" && hook.target.is_none_or(|name| name == target)
        }) {
            if check_writes {
                crate::memory::check_hook_write_in_arm(scope, hook.write)?;
            }
            if continues && let Some(pc) = hook.continuation {
                scope.depend_on(pc);
            }
        }

        // A hook declared later fires only for a trigger in its own block.
        for stmt in self
            .forward_exhaust_scopes
            .iter()
            .filter(|forward| forward.parent == parent)
            .flat_map(|forward| forward.later)
        {
            let StatementKind::Hook {
                name,
                event,
                filter,
                body,
                ..
            } = &stmt.kind
            else {
                continue;
            };
            if event.kind != "on_exhaust"
                || matches!(filter, Some(HookFilter::Properties(props)) if !props.iter().any(|prop| {
                    prop.kind.name.kind == "target"
                        && matches!(&prop.kind.value.kind, ExpressionKind::Name(name) if name.kind == target)
                }))
            {
                continue;
            }
            let mut compiler = self.clone();
            let mut control = hook_scope(scope);
            control.pc = Trust::Top;
            let filter_trust = if let Some(HookFilter::Expression(expr)) = filter {
                let Ok(value) = compiler.expected_expr(&mut control, expr, &Type::scalar("Bool"))
                else {
                    continue;
                };
                value.trust
            } else {
                Trust::Top
            };
            let path = join(parent, name.kind);
            let guard = continues && compiler.has_guard(&control, &path, body);
            if (guard || check_writes) && compiler.hook_block(&mut control, &path, body).is_ok() {
                if check_writes {
                    crate::memory::check_hook_write_in_arm(
                        scope,
                        crate::memory::hook_write(&control.memory_accesses),
                    )?;
                }
                if guard {
                    scope.depend_on(control.pc.meet(filter_trust));
                }
            }
        }
        Ok(())
    }

    /// Use expression continuation analysis to detect traps while ignoring ordinary
    /// step completion as a source of guards.
    fn has_guard(&self, scope: &Scope, hook: &str, body: &'s Block<'s>) -> bool {
        let mut compiler = self.clone();
        compiler.checking_exhaust_guard = true;
        let mut scope = scope.clone();
        if compiler.hook_block(&mut scope, hook, body).is_err() {
            return false;
        }
        scope.dependent_continuation
            || compiler.opcodes.iter().any(|op| {
                within(&op.path, hook) && matches!(op.op.as_str(), "require" | "escalate" | "abort")
            })
    }

    pub(crate) fn depend_on_completion(&self, scope: &mut Scope, pc: Trust, dependent: bool) {
        if self.checking_exhaust_guard && !dependent {
            scope.pc = scope.pc.meet(pc);
        } else {
            scope.depend_on(pc);
        }
    }

    fn step_with_hooks(
        &mut self,
        scope: &mut Scope,
        path: &str,
        step: &'s Step<'s>,
    ) -> Result<(Value, Bound)> {
        if matches!(
            &step.kind,
            StepKind::Call {
                approval: Some(_),
                ..
            }
        ) {
            let approval = join(path, "approval");
            self.apply_step_hooks(scope, &approval, true)?;
            self.apply_step_hooks(scope, &approval, false)?;
        }
        self.apply_step_hooks(scope, path, true)?;
        let result = self.step(scope, path, step)?;
        self.apply_step_hooks(scope, path, false)?;
        if matches!(step.kind, StepKind::Revise { .. }) {
            self.apply_exhaust_hooks(scope, path)?;
        }
        Ok(result)
    }

    fn apply_step_hooks(&self, scope: &mut Scope, path: &str, before: bool) -> Result<()> {
        let target = path.rsplit('/').next().expect("step path");
        for hook in self.step_hooks.iter().filter(|hook| {
            matches!(
                hook.event,
                "on_step_start" | "on_step_complete" | "on_error"
            ) && (hook.event == "on_step_start") == before
                && hook.target.is_none_or(|name| name == target)
        }) {
            crate::memory::check_hook_write_in_arm(scope, hook.write)?;
            if let Some(pc) = hook.continuation {
                scope.depend_on(pc);
            }
        }
        Ok(())
    }

    fn prove_choice(&mut self, scope: &mut Scope, condition: &'s Expression<'s>) -> Result<()> {
        let ExpressionKind::Binary { first, rest } = &condition.kind else {
            if let ExpressionKind::Group(inner) = &condition.kind {
                self.prove_choice(scope, inner)?;
            }
            return Ok(());
        };
        if rest
            .iter()
            .all(|operand| operand.operator.kind == BinaryOperator::And)
        {
            self.prove_choice(scope, first)?;
            for operand in rest {
                self.prove_choice(scope, &operand.operand)?;
            }
            return Ok(());
        }
        if let [operand] = rest.as_slice()
            && matches!(
                operand.operator.kind,
                BinaryOperator::Is | BinaryOperator::Eq
            )
            && let Some(choice) = string(&operand.operand)
        {
            let value = self.expr(scope, first)?;
            if let Some(receipt) = value.receipt {
                scope.choices.insert(receipt, choice);
            }
        }
        Ok(())
    }

    pub(crate) fn block(
        &mut self,
        scope: &mut Scope,
        path: &str,
        block: &'s Block<'s>,
    ) -> Result<(Option<Value>, Bound, bool)> {
        self.block_with_result(scope, path, block, None)
    }

    pub(crate) fn block_with_result(
        &mut self,
        scope: &mut Scope,
        path: &str,
        block: &'s Block<'s>,
        result: Option<&Type>,
    ) -> Result<(Option<Value>, Bound, bool)> {
        let bound = self.statements(scope, path, &block.kind.statements)?;
        let Some(exit) = &block.kind.exit else {
            return Ok((None, bound, false));
        };
        let exit_path = join(path, "$exit");
        let (value, extra, terminal) = match &exit.kind {
            Exit::Emit(expr) | Exit::Yield(expr) => {
                let mut value = self.expr_with_result(scope, expr, result)?;
                if !value.ty.bindable() {
                    return Err(error(
                        "E0502",
                        exit.span,
                        "a block cannot export an authority handle",
                    ));
                }
                if value.escaped_entry_handle {
                    return Err(error(
                        "E0407",
                        exit.span,
                        "arm-local EntryHandle cannot escape its concurrent arm",
                    ));
                }
                if let Some(ty) = result {
                    value = Self::expected_value(scope, value, ty, expr.span)?;
                    set_result_type(&mut value, ty);
                }
                let op = if matches!(exit.kind, Exit::Yield(_)) {
                    "yield"
                } else {
                    "emit"
                };
                self.emit(&exit_path, op, json!(value), exit.span)?;
                (Some(value), Bound::default(), true)
            }
            Exit::Continue(props) | Exit::Break(props) => {
                let value = self.record(scope, props)?;
                let state = &scope.values["state"];
                if unify(&state.ty, &value.ty).is_none() || !value.ty.bindable() {
                    return Err(error(
                        "E0305",
                        exit.span,
                        "revise exit state differs from initial state type",
                    ));
                }
                if value.escaped_entry_handle {
                    return Err(error(
                        "E0407",
                        exit.span,
                        "arm-local EntryHandle cannot escape its concurrent arm",
                    ));
                }
                let op = if matches!(exit.kind, Exit::Continue(_)) {
                    scope.join_back_edge(scope.pc, value.trust);
                    "continue"
                } else {
                    "break"
                };
                self.emit(&exit_path, op, json!(value), exit.span)?;
                (Some(value), Bound::default(), true)
            }
            Exit::Abort(reason) => {
                let reason = self.expected_expr(scope, reason, &Type::scalar("Text"))?;
                self.emit(&exit_path, "abort", json!(reason), exit.span)?;
                scope.depend_on(reason.trust);
                (None, Bound::default(), true)
            }
            Exit::ReviseDispatch(dispatch) => {
                let (value, cost) = self.dispatch(
                    scope,
                    &exit_path,
                    dispatch,
                    exit.span,
                    ExitMode::Revise,
                    None,
                )?;
                (value, cost, true)
            }
        };
        let value = value.map(|value| under_pc(value, scope.pc));
        Ok((value, bound.add(extra, exit.span)?, terminal))
    }

    fn dispatch(
        &mut self,
        scope: &mut Scope,
        path: &str,
        dispatch: &'s Dispatch<'s>,
        span: Span,
        mode: ExitMode,
        result_type: Option<&Type>,
    ) -> Result<(Option<Value>, Bound)> {
        let subject = self.expr(scope, &dispatch.subject)?;
        let mut fallthrough = scope.pc.meet(subject.trust);
        let mut seen = Coverage::default();
        let mut bound = Bound::default();
        let mut result = None;
        let mut continuation = scope.pc;
        let mut dependent = false;
        let mut spent = scope.spent.clone();
        let mut wire_arms = Vec::new();
        self.emit(
            path,
            if dispatch.kind == DispatchKind::Branch {
                "branch"
            } else {
                "match"
            },
            Json::Null,
            span,
        )?;
        let opcode = self.opcodes.len() - 1;
        let arms = dispatch
            .arms
            .iter()
            .map(|arm| (Some(&arm.kind.guard), &arm.kind.body))
            .chain(dispatch.fallback.iter().map(|body| (None, body.as_ref())));
        let prior_access_count = scope.memory_accesses.len();
        for (index, (guard, body)) in arms.enumerate() {
            if seen.all {
                return Err(error("E0301", body.span, "unreachable dispatch arm"));
            }
            let arm_path = join(path, &format!("$arm{index}"));
            let mut nested = scope.clone();
            nested.back_edge = None;
            nested.pc = fallthrough;
            nested.dependent_continuation = false;
            nested.memory_accesses.clear();
            nested.hook_accesses.clear();
            let guard = match guard {
                Some(Guard::When(condition)) => {
                    let value =
                        self.expected_expr(&mut nested, condition, &Type::scalar("Bool"))?;
                    fallthrough = nested.pc.meet(value.trust);
                    nested.pc = fallthrough;
                    self.prove_choice(&mut nested, condition)?;
                    json!({"when": value})
                }
                Some(Guard::Pattern(pattern)) => {
                    Self::pattern(&mut nested, &arm_path, &subject, pattern, &mut seen)?
                }
                None => {
                    seen.all = true;
                    json!({"fallback": true})
                }
            };
            let (value, cost, terminal) =
                self.block_with_result(&mut nested, &arm_path, body, result_type)?;
            if let Some((pc, state)) = nested.back_edge {
                scope.join_back_edge(pc, state);
            }
            if mode == ExitMode::Value && value.is_none() || mode == ExitMode::Revise && !terminal {
                return Err(error(
                    if mode == ExitMode::Revise {
                        "E0305"
                    } else {
                        "E0301"
                    },
                    body.span,
                    "dispatch arm has no required exit value",
                ));
            }
            if let Some(value) = value {
                result = Some(merge_values(result, value, body.span)?);
            }
            bound = bound.max(cost);
            continuation = continuation.meet(nested.pc);
            dependent |= nested.dependent_continuation;
            spent.extend(nested.spent);
            if scope.deferred_outbox {
                crate::memory::check_read_after_write_in_barrier(
                    &scope.memory_accesses[..prior_access_count],
                    &nested.memory_accesses,
                )?;
            }
            scope.memory_accesses.extend(nested.memory_accesses);
            scope.hook_accesses.extend(nested.hook_accesses);
            wire_arms.push(json!({"body": arm_path, "guard": guard}));
        }
        if (mode != ExitMode::Statement || dispatch.kind == DispatchKind::Match)
            && !seen.total(&subject.ty)
        {
            return Err(error(
                if mode == ExitMode::Revise {
                    "E0305"
                } else {
                    "E0301"
                },
                span,
                "dispatch is not total",
            ));
        }
        if dependent || mode == ExitMode::Revise {
            self.depend_on_completion(scope, continuation, dependent);
        }
        scope.spent = spent;
        self.opcodes[opcode].operands = json!({"subject": subject, "arms": wire_arms});
        Ok((result.map(|value| value.reference(path)), bound))
    }

    fn pattern(
        scope: &mut Scope,
        path: &str,
        subject: &Value,
        pattern: &Pattern<'_>,
        seen: &mut Coverage,
    ) -> Result<Json> {
        match &pattern.kind {
            PatternKind::Wildcard => {
                seen.all = true;
                Ok(json!({"wildcard": true}))
            }
            PatternKind::Binding(name) => {
                if !subject.ty.bindable() {
                    return Err(error(
                        "E0501",
                        name.span,
                        "pattern cannot alias an authority handle",
                    ));
                }
                seen.all = true;
                bind(
                    scope,
                    name,
                    subject.clone().reference(&join(path, name.kind)),
                )?;
                Ok(json!({"bind": name.kind}))
            }
            PatternKind::Some(name) => {
                let Type::Optional(item) = &subject.ty else {
                    return Err(error(
                        "E0201",
                        pattern.span,
                        "some pattern requires Optional",
                    ));
                };
                seen.mark("some", pattern.span)?;
                let binding = Value::new(*item.clone(), subject.trust, Json::Null)
                    .reference(&join(path, name.kind));
                bind(scope, name, binding)?;
                Ok(json!({"some": name.kind}))
            }
            PatternKind::Literal(literal) => {
                let value = literal_value(*literal, pattern.span)?;
                let receipt_choice = subject
                    .receipt
                    .as_ref()
                    .and(value.expression["literal"].as_str());
                if let (Some(choice), Some(receipt)) = (receipt_choice, &subject.receipt) {
                    scope.choices.insert(receipt.clone(), choice.into());
                } else {
                    expect(&value, &subject.ty, pattern.span)?;
                }
                seen.mark(&value.expression["literal"].to_string(), pattern.span)?;
                if subject.ty.contains_union() {
                    Ok(json!({"literal": crate::binding::tagged(
                        &json!(value.ty),
                        value.expression["literal"].clone(),
                    )}))
                } else {
                    Ok(json!({"literal": value.expression["literal"]}))
                }
            }
            PatternKind::Alternatives(items)
                if items
                    .iter()
                    .all(|item| matches!(item.kind, PatternKind::Literal(_))) =>
            {
                let mut alternatives = Vec::new();
                for item in items {
                    let mut local = scope.clone();
                    alternatives.push(Self::pattern(&mut local, path, subject, item, seen)?);
                }
                Ok(json!({"alternatives": alternatives}))
            }
            _ => Err(error("E0301", pattern.span, "unsupported pattern")),
        }
    }

    pub(crate) fn pure_dispatch(
        &mut self,
        scope: &mut Scope,
        dispatch: &'s Dispatch<'s>,
        span: Span,
        result_type: Option<&Type>,
    ) -> Result<Value> {
        // Pure expressions carry their own nested IR so their identity is independent
        // of source byte offsets and the enclosing statement can still short circuit.
        let op_start = self.opcodes.len();
        let edge_start = self.edges.len();
        let path = format!("$expression{}", self.inline_expressions);
        self.inline_expressions += 1;
        let mut pure = scope.clone();
        pure.dependent_continuation = false;
        pure.pure = true;
        let (value, _) = self.dispatch(
            &mut pure,
            &path,
            dispatch,
            span,
            ExitMode::Value,
            result_type,
        )?;
        let ops = self.opcodes.split_off(op_start);
        let edges = self.edges.split_off(edge_start);
        let mut result = value.expect("value dispatch is total");
        result.expression = json!({"dispatch": ops, "edges": edges});
        result.traps = pure.dependent_continuation;
        if result.traps {
            scope.depend_on(pure.pc);
        }
        Ok(result)
    }

    pub(crate) fn control_step(
        &mut self,
        scope: &mut Scope,
        path: &str,
        step: &'s Step<'s>,
    ) -> Result<(Value, Bound)> {
        match &step.kind {
            StepKind::Dispatch(dispatch) => {
                let (value, bound) =
                    self.dispatch(scope, path, dispatch, step.span, ExitMode::Value, None)?;
                Ok((value.expect("value dispatch is total"), bound))
            }
            StepKind::Parallel {
                properties: props,
                arms,
            } => self.parallel(scope, path, props, arms, step.span),
            StepKind::Revise {
                properties: props,
                body,
            } => self.revise(scope, path, props, body, step.span),
            StepKind::ForEach(item) => self.item_loop(scope, path, Loop::Each(item), step.span),
            StepKind::For {
                item,
                source,
                accumulator,
                properties,
                body,
            } => self.item_loop(
                scope,
                path,
                Loop::Sequential {
                    item,
                    source,
                    accumulator,
                    properties,
                    body,
                },
                step.span,
            ),
            _ => Err(error("E0901", step.span, "step is deferred beyond RC1")),
        }
    }

    fn parallel(
        &mut self,
        scope: &mut Scope,
        path: &str,
        props: &'s [Property<'s>],
        arms: &'s [Node<ParallelArm<'s>>],
        span: Span,
    ) -> Result<(Value, Bound)> {
        let props = properties(props)?;
        only(&props, &["max_concurrency", "fail_fast"])?;
        let max_concurrency = required(&props, "max_concurrency", span, "E0701")?;
        let max_concurrency = integer(max_concurrency).filter(|n| *n > 0).ok_or_else(|| {
            error(
                "E0701",
                max_concurrency.span,
                "parallel requires finite max_concurrency",
            )
        })?;
        let fail_fast = props
            .get("fail_fast")
            .map(|expr| match expr.kind {
                ExpressionKind::Literal(Literal::Bool(value)) => Ok(value),
                _ => Err(error("E0201", expr.span, "fail_fast must be Boolean")),
            })
            .transpose()?
            .unwrap_or(false);
        self.emit(path, "parallel", Json::Null, span)?;
        let opcode = self.opcodes.len() - 1;
        let mut fields = BTreeMap::new();
        let mut spent = BTreeSet::new();
        let mut bound = Bound::default();
        let mut pc = scope.pc;
        let mut dependent = false;
        let mut wire_arms = Vec::new();
        let mut arm_accesses = Vec::new();
        let mut arm_hook_accesses = Vec::new();
        for arm in arms {
            let arm_path = join(path, arm.kind.name.kind);
            let mut nested = scope.clone();
            nested.memory_accesses.clear();
            nested.hook_accesses.clear();
            nested.deferred_outbox = true;
            nested.concurrent_depth = scope.concurrent_depth + 1;
            nested.optional_arm = scope.optional_arm || arm.kind.optional.is_some();
            let (mut value, mut cost) =
                self.step_with_hooks(&mut nested, &arm_path, &arm.kind.step)?;
            if !value.ty.bindable() {
                return Err(error(
                    "E0502",
                    arm.span,
                    "parallel arm cannot export an authority handle",
                ));
            }
            value.mark_escaped_entry_handles();
            let grace = arm
                .kind
                .optional
                .as_ref()
                .map(|optional| {
                    let props = properties(&optional.kind)?;
                    only(&props, &["grace"])?;
                    duration(required(&props, "grace", optional.span, "E0702")?)
                })
                .transpose()?;
            if let Some(grace) = grace {
                cost.active_ms = cost
                    .active_ms
                    .checked_add(grace)
                    .ok_or_else(|| error("E0701", arm.span, "optional grace overflow"))?;
                value.ty = Type::Optional(Box::new(value.ty));
                value.fields.clear();
            }
            for receipt in nested.spent.difference(&scope.spent) {
                if !spent.insert(receipt.clone()) {
                    return Err(error(
                        "E0501",
                        arm.span,
                        "parallel arms can consume the same receipt",
                    ));
                }
            }
            pc = pc.meet(nested.pc);
            dependent |= nested.dependent_continuation;
            // This serial upper bound is valid for any allowed lane schedule.
            bound = bound.add(cost, arm.span)?;
            fields.insert(arm.kind.name.kind.into(), value);
            arm_accesses.push(nested.memory_accesses);
            arm_hook_accesses.push(nested.hook_accesses);
            wire_arms.push(json!({"path": arm_path, "grace_ms": grace}));
        }
        crate::memory::check_parallel_accesses(&arm_accesses)?;
        crate::memory::check_parallel_hook_accesses(&arm_accesses, &arm_hook_accesses)?;
        let prior_access_count = scope.memory_accesses.len();
        for accesses in arm_accesses {
            if scope.deferred_outbox {
                crate::memory::check_read_after_write_in_barrier(
                    &scope.memory_accesses[..prior_access_count],
                    &accesses,
                )?;
            }
            scope.memory_accesses.extend(accesses);
        }
        for hooks in arm_hook_accesses {
            scope.hook_accesses.extend(hooks);
        }
        self.depend_on_completion(scope, pc, dependent);
        scope.spent.extend(spent);
        self.opcodes[opcode].operands =
            json!({"max_concurrency": max_concurrency, "fail_fast": fail_fast, "arms": wire_arms});
        Ok((Value::record(fields).reference(path), bound))
    }

    fn revise(
        &mut self,
        scope: &mut Scope,
        path: &str,
        props: &'s [Property<'s>],
        body: &'s Block<'s>,
        span: Span,
    ) -> Result<(Value, Bound)> {
        let props = properties(props)?;
        only(&props, &["initial", "max_iterations", "on_exhaust"])?;
        let initial = self.expr(scope, required(&props, "initial", span, "E0305")?)?;
        if !matches!(initial.ty, Type::Record(_)) || !initial.ty.bindable() {
            return Err(error(
                "E0305",
                span,
                "revise initial state must be a record without receipts",
            ));
        }
        if initial.escaped_entry_handle {
            return Err(error(
                "E0407",
                span,
                "arm-local EntryHandle cannot escape its concurrent arm",
            ));
        }
        let (count, max) =
            self.counter(scope, required(&props, "max_iterations", span, "E0701")?)?;
        let on_exhaust = required(&props, "on_exhaust", span, "E0305")?;
        let (action, failure) = match &on_exhaust.kind {
            ExpressionKind::Name(name)
                if matches!(name.kind, "emit_state" | "cancel" | "escalate") =>
            {
                (name.kind, None)
            }
            ExpressionKind::Failure(failure) => (
                match failure.kind.action {
                    FailureAction::Cancel => "cancel",
                    FailureAction::Escalate => "escalate",
                },
                Some(&failure.kind.reason),
            ),
            _ => {
                return Err(error(
                    "E0305",
                    on_exhaust.span,
                    "unsupported revise exhaustion action",
                ));
            }
        };
        self.emit(path, "revise", json!({"initial": initial, "max_iterations": count, "upper_bound": max, "on_exhaust": action}), span)?;
        if let Some(reason) = failure {
            // The reason is evaluated only on exhaustion, in the enclosing scope.
            let reason = self.expected_expr(&mut scope.clone(), reason, &Type::scalar("Text"))?;
            self.emit(
                &join(path, "$exhaust/$exit"),
                if action == "cancel" {
                    "abort"
                } else {
                    "escalate"
                },
                json!(reason),
                on_exhaust.span,
            )?;
        }
        let (nested, (value, bound, terminal)) = self.loop_body(
            loop_scope(scope, count.trust),
            max,
            Some(("state", initial.clone().reference(&join(path, "$state")))),
            |compiler, nested| compiler.block(nested, path, body),
        )?;
        if !terminal {
            return Err(error("E0305", body.span, "revise requires a total exit"));
        }
        if max > 0 {
            self.depend_on_completion(scope, nested.pc, nested.dependent_continuation);
        }
        if scope.deferred_outbox {
            crate::memory::check_read_after_write_in_barrier(
                &scope.memory_accesses,
                &nested.memory_accesses,
            )?;
            if max > 1 {
                crate::memory::check_read_after_write_in_barrier(
                    &nested.memory_accesses,
                    &nested.memory_accesses,
                )?;
            }
        }
        scope.memory_accesses.extend(nested.memory_accesses);
        scope.hook_accesses.extend(nested.hook_accesses);
        let result = if let Some(value) = value.filter(|_| max > 0) {
            merge_values(Some(initial), value, span)?
        } else {
            initial
        };
        Ok((
            under_pc(result, scope.pc).reference(path),
            bound.multiply(max, span)?,
        ))
    }

    pub(crate) fn counter(
        &mut self,
        scope: &mut Scope,
        expr: &'s Expression<'s>,
    ) -> Result<(Value, u64)> {
        let value = self.expected_expr(scope, expr, &Type::scalar("Int"))?;
        let bound = integer(expr)
            .or_else(|| {
                value.expression["ref"]
                    .as_str()
                    .filter(|r| r.starts_with("policy."))
                    .and(value.range)
                    .and_then(|(min, max)| (min >= 0).then_some(max as u64))
            })
            .ok_or_else(|| {
                error(
                    "E0701",
                    expr.span,
                    "missing finite literal or bounded policy counter",
                )
            })?;
        Ok((value, bound))
    }

    fn item_loop(
        &mut self,
        scope: &mut Scope,
        path: &str,
        kind: Loop<'s>,
        span: Span,
    ) -> Result<(Value, Bound)> {
        let (item, source, props, body, accumulator) = match kind {
            Loop::Each(item) => (
                &item.item,
                &item.source,
                item.properties.as_slice(),
                &item.body,
                None,
            ),
            Loop::Sequential {
                item,
                source,
                accumulator,
                properties,
                body,
            } => (item, source, properties, body, Some(accumulator)),
        };
        let source = self.lookup_path(scope, source)?;
        let Type::List(item_ty) = &source.ty else {
            return Err(error("E0201", span, "loop source must be a List"));
        };
        let props = properties(props)?;
        only(
            &props,
            if accumulator.is_some() {
                &["max_items"]
            } else {
                &["max_items", "parallel"]
            },
        )?;
        let (count, max) = self.counter(scope, required(&props, "max_items", span, "E0701")?)?;
        let parallel = props
            .get("parallel")
            .map(|expr| {
                integer(expr).filter(|n| *n > 0).ok_or_else(|| {
                    error(
                        "E0701",
                        expr.span,
                        "parallel must be a positive integer literal",
                    )
                })
            })
            .transpose()?;
        let initial = if let Some(acc) = accumulator {
            let ty = self.resolve_type(&acc.kind.ty)?;
            let initial = self.expected_expr(scope, &acc.kind.initial, &ty)?;
            Some((acc.kind.name.kind, ty, initial))
        } else {
            None
        };
        let selector = source.trust.meet(count.trust);
        let concurrent = accumulator.is_none() && parallel.unwrap_or(1) > 1;
        let mut nested = loop_scope(scope, selector);
        nested.memory_accesses.clear();
        nested.hook_accesses.clear();
        if concurrent {
            nested.deferred_outbox = true;
            nested.concurrent_depth = scope.concurrent_depth + 1;
        }
        bind(
            &mut nested,
            item,
            Value::new(*item_ty.clone(), source.trust, Json::Null).reference(&join(path, "$item")),
        )?;
        if let (Some(acc), Some((_, _, initial))) = (accumulator, &initial) {
            bind(
                &mut nested,
                &acc.kind.name,
                initial.clone().reference(&join(path, "$acc")),
            )?;
        }
        let op = if accumulator.is_some() {
            "for"
        } else {
            "for_each"
        };
        self.emit(
            path,
            op,
            json!({"item": item.kind, "source": source, "max_items": count, "upper_bound": max,
            "parallel": parallel, "accumulator": initial}),
            span,
        )?;
        let state = initial
            .as_ref()
            .map(|(name, _, value)| (*name, value.clone().reference(&join(path, "$acc"))));
        let (nested, (value, bound, _)) =
            self.loop_body(nested, max, state, |compiler, nested| {
                let result = compiler.block(nested, path, body)?;
                if let Some(value) = &result.0 {
                    nested.join_back_edge(nested.pc, value.trust);
                }
                Ok(result)
            })?;
        let value = if let Some((_, ty, initial)) = initial {
            let value = value
                .ok_or_else(|| error("E0301", body.span, "loop must yield or emit a value"))?;
            expect(&value, &ty, body.span)?;
            if max == 0 {
                initial
            } else {
                merge_values(Some(initial), value, body.span)?
            }
        } else {
            let (item_type, trust) = value.map_or((Type::Empty, Trust::Top), |v| (v.ty, v.trust));
            Value::new(Type::list(item_type), trust, Json::Null)
        };
        if concurrent {
            if value.ty.contains_entry_handle() {
                return Err(error(
                    "E0407",
                    body.span,
                    "concurrent for_each cannot export an arm-local EntryHandle",
                ));
            }
            crate::memory::check_concurrent_loop_accesses(&nested.memory_accesses)?;
            crate::memory::check_concurrent_loop_hook_accesses(
                &nested.memory_accesses,
                &nested.hook_accesses,
            )?;
        }
        if scope.deferred_outbox {
            crate::memory::check_read_after_write_in_barrier(
                &scope.memory_accesses,
                &nested.memory_accesses,
            )?;
            if !concurrent && max > 1 {
                crate::memory::check_read_after_write_in_barrier(
                    &nested.memory_accesses,
                    &nested.memory_accesses,
                )?;
            }
        }
        scope.memory_accesses.extend(nested.memory_accesses);
        scope.hook_accesses.extend(nested.hook_accesses);
        self.depend_on_completion(
            scope,
            if max == 0 { selector } else { nested.pc },
            max > 0 && nested.dependent_continuation,
        );
        Ok((
            under_pc(value, scope.pc).reference(path),
            bound.multiply(max, span)?,
        ))
    }

    fn loop_body<T>(
        &mut self,
        mut entry: Scope,
        max: u64,
        state: Option<(&str, Value)>,
        compile: impl Fn(&mut Self, &mut Scope) -> Result<T>,
    ) -> Result<(Scope, T)> {
        // A speculative pass may assign consumers only to decisions made at
        // this loop depth. Those decisions and their opcodes belong to the body.
        let checkpoint = (max > 1).then(|| {
            (
                self.opcodes.len(),
                self.edges.len(),
                self.inline_expressions,
                self.spans.clone(),
                self.agents.clone(),
                self.hook_bounds.clone(),
                self.decisions.clone(),
            )
        });
        let mut state_trust = state.as_ref().map_or(Trust::Top, |(_, value)| value.trust);
        loop {
            let mut nested = entry.clone();
            if let Some((name, initial)) = &state {
                let value = if max > 1 {
                    Value::new(initial.ty.clone(), state_trust, initial.expression.clone())
                } else {
                    initial.clone()
                };
                nested.values.insert((*name).into(), value);
            }
            let result = compile(self, &mut nested)?;
            let Some((opcodes, edges, expressions, spans, agents, hooks, decisions)) = &checkpoint
            else {
                return Ok((nested, result));
            };
            let Some((back_pc, back_state)) = nested.back_edge else {
                return Ok((nested, result));
            };
            let pc = entry.pc.meet(back_pc);
            let trust = if state.is_some() {
                state_trust.meet(back_state).meet(back_pc)
            } else {
                state_trust
            };
            if pc == entry.pc && trust == state_trust {
                return Ok((nested, result));
            }
            entry.pc = pc;
            state_trust = trust;
            self.opcodes.truncate(*opcodes);
            self.edges.truncate(*edges);
            self.inline_expressions = *expressions;
            self.spans.clone_from(spans);
            self.agents.clone_from(agents);
            self.hook_bounds.clone_from(hooks);
            self.decisions.clone_from(decisions);
        }
    }
}

enum Loop<'s> {
    Each(&'s ItemLoop<'s>),
    Sequential {
        item: &'s Name<'s>,
        source: &'s Path<'s>,
        accumulator: &'s Node<Accumulator<'s>>,
        properties: &'s [Property<'s>],
        body: &'s Block<'s>,
    },
}

fn hook_scope(scope: &Scope) -> Scope {
    let mut nested = scope.clone();
    nested.pc = Trust::Untrusted;
    nested.dependent_continuation = false;
    nested.restrict_decisions = true;
    nested.loop_depth += 1;
    nested.memory_accesses.clear();
    nested.hook_accesses.clear();
    nested
}

fn loop_scope(scope: &Scope, selector: Trust) -> Scope {
    let mut nested = scope.clone();
    nested.loop_depth += 1;
    nested.pc = scope.pc.meet(selector);
    nested.back_edge = None;
    nested.memory_accesses.clear();
    nested.hook_accesses.clear();
    nested
}

fn bind(scope: &mut Scope, name: &Name<'_>, value: Value) -> Result<()> {
    if matches!(name.kind, "in" | "run" | "env" | "policy" | "state")
        || scope.values.insert(name.kind.into(), value).is_some()
    {
        return Err(error(
            "E0102",
            name.span,
            format!("name `{}` is already in scope or reserved", name.kind),
        ));
    }
    Ok(())
}

fn set_result_type(value: &mut Value, ty: &Type) {
    value.ty.clone_from(ty);
    if let Some(fields) = ty.fields() {
        for (name, field) in &mut value.fields {
            if let Some(ty) = fields.get(name) {
                set_result_type(field, ty);
            }
        }
    }
}

fn under_pc(mut value: Value, pc: Trust) -> Value {
    value.trust = value.trust.meet(pc);
    for field in value.fields.values_mut() {
        *field = under_pc(field.clone(), pc);
    }
    if !pc.satisfies(Trust::VerifiedOp) {
        value.within = None;
    }
    value
}

fn merge_values(prior: Option<Value>, value: Value, span: Span) -> Result<Value> {
    let Some(prior) = prior else {
        return Ok(value);
    };
    let ty = unify(&prior.ty, &value.ty)
        .ok_or_else(|| error("E0201", span, "arm result types differ"))?;
    // A join forgets branch-local refinements and recomputes projections from the joined type.
    let mut merged = Value::new(ty, prior.trust.meet(value.trust), Json::Null);
    merged.escaped_entry_handle = prior.escaped_entry_handle || value.escaped_entry_handle;
    Ok(merged)
}

#[derive(Default)]
struct Coverage {
    all: bool,
    values: BTreeSet<String>,
}

impl Coverage {
    fn mark(&mut self, key: &str, span: Span) -> Result<()> {
        if self.values.insert(key.into()) {
            Ok(())
        } else {
            Err(error("E0301", span, "duplicate dispatch pattern"))
        }
    }

    fn total(&self, ty: &Type) -> bool {
        self.all
            || (ty == &Type::scalar("Bool")
                && self.values.contains("true")
                && self.values.contains("false"))
            || (matches!(ty, Type::Optional(_))
                && self.values.contains("some")
                && self.values.contains("null"))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn drain_hook_in_parallel_uses_immediate_memory_results() {
        let compiled = crate::compile(
            "drain.afl",
            r#"afl 1
workflow arm_drain {
  limits { max_active_wall: 10m, max_wall: 10m }
  memory kv : KeyValue<Identifier, Text> {
    scope: run
    min_trust: Untrusted
  }
  step joined = parallel(max_concurrency: 2, fail_fast: true) {
    worker: branch true {
      true => {
        hook drained on_drain() for arm_drain {
          step drain_put = call kv.put(key: frame_key(), value: "drained", timeout: 1m)
          let drain_version: Int = drain_put.version
        }
        emit true
      }
      else => { emit false }
    }
  }
  outputs { done: joined.worker }
}
"#,
        )
        .unwrap();
        let put = compiled
            .ir
            .opcodes
            .iter()
            .find(|op| op.path.ends_with("/drain_put"))
            .unwrap();
        assert_eq!(put.operands["deferred"], serde_json::json!(false));
    }

    #[test]
    fn parallel_teardown_reads_after_arm_write() {
        crate::compile(
            "cleanup.afl",
            r#"afl 1
workflow cleanup_reads {
  limits { max_active_wall: 20m, max_wall: 20m }
  memory kv : KeyValue<Identifier, Text> {
    scope: run
    min_trust: Untrusted
  }
  step joined = parallel(max_concurrency: 2) {
    worker: branch true {
      true => {
        step arm_put = call kv.put(key: frame_key(), value: "written", timeout: 1m)
        cleanup(on: always) {
          step cleanup_get = call kv.get(key: frame_key(), timeout: 1m)
          hook cleanup_drain on_drain() for cleanup_reads {
            step drain_get = call kv.get(key: frame_key(), timeout: 1m)
          }
        }
        obligation finish(on: always) {
          step obligation_get = call kv.get(key: frame_key(), timeout: 1m)
          hook obligation_drain on_drain() for cleanup_reads {
            step drain_get = call kv.get(key: frame_key(), timeout: 1m)
          }
        }
        emit true
      }
      else => { emit false }
    }
  }
  outputs { done: joined.worker }
}
"#,
        )
        .unwrap();
    }

    #[test]
    fn parallel_cleanup_reads_after_its_own_write() {
        crate::compile(
            "cleanup.afl",
            r#"afl 1
workflow cleanup_writes {
  limits { max_active_wall: 20m, max_wall: 20m }
  memory kv : KeyValue<Identifier, Text> {
    scope: run
    min_trust: Untrusted
  }
  step joined = parallel(max_concurrency: 2) {
    worker: branch true {
      true => {
        hook read_on_drain on_drain() for cleanup_writes {
          step arm_get = call kv.get(key: frame_key(), timeout: 1m)
        }
        obligation finish(on: always) {
          step obligation_put = call kv.put(key: frame_key(), value: "written", timeout: 1m)
          step obligation_get = call kv.get(key: frame_key(), timeout: 1m)
        }
        cleanup(on: always) {
          step cleanup_put = call kv.put(key: frame_key(), value: "written", timeout: 1m)
          step cleanup_get = call kv.get(key: frame_key(), timeout: 1m)
          step checked = branch true {
            true => {
              step branch_get = call kv.get(key: frame_key(), timeout: 1m)
              emit branch_get.found
            }
            else => { emit false }
          }
        }
        emit true
      }
      else => { emit false }
    }
  }
  outputs { done: joined.worker }
}
"#,
        )
        .unwrap();
    }

    #[test]
    fn parallel_arm_rejects_read_after_write() {
        let err = crate::compile(
            "parallel.afl",
            r#"afl 1
workflow arm_reads {
  limits { max_active_wall: 10m, max_wall: 10m }
  memory kv : KeyValue<Identifier, Text> {
    scope: run
    min_trust: Untrusted
  }
  step joined = parallel(max_concurrency: 2) {
    worker: branch true {
      true => {
        step arm_put = call kv.put(key: frame_key(), value: "written", timeout: 1m)
        step arm_get = call kv.get(key: frame_key(), timeout: 1m)
        emit arm_get.found
      }
      else => { emit false }
    }
  }
  outputs { done: joined.worker }
}
"#,
        )
        .err()
        .unwrap();
        assert_eq!(err.diagnostics[0].code, "E0407");
    }
}

#[cfg(test)]
mod cleanup_tests {
    fn workflow(body: &str) -> String {
        format!(
            "afl 1
workflow w {{
  limits {{ max_wall: 5m, max_active_wall: 5m }}
  {body}
  outputs {{ done: true }}
}}
"
        )
    }

    fn assert_misplaced_cleanup(body: &str) {
        let source = workflow(body);
        let err = crate::compile("cleanup.afl", &source).err().unwrap();
        assert_eq!(err.diagnostics[0].code, "E0301");
        assert!(err.diagnostics[0].message.contains("cleanup is only"));
    }

    #[test]
    fn cleanup_in_obligation_is_rejected() {
        assert_misplaced_cleanup(
            "obligation finish(on: error) { cleanup(on: always) { let witness = true } }",
        );
    }

    #[test]
    fn cleanup_in_cleanup_is_rejected() {
        assert_misplaced_cleanup(
            "cleanup(on: always) { cleanup(on: always) { let witness = true } }",
        );
    }

    #[test]
    fn cleanup_in_loop_is_rejected() {
        let source = workflow(
            "step seen = for_each item in in.items with (max_items: 4) {
    cleanup(on: always) { let witness = true }
    yield item
  }",
        )
        .replace(
            "workflow w {",
            "workflow w {\n  inputs { items: List<Text> }",
        );
        let err = crate::compile("cleanup.afl", &source).err().unwrap();
        assert_eq!(err.diagnostics[0].code, "E0301");
        assert!(err.diagnostics[0].message.contains("cleanup is only"));
    }

    #[test]
    fn cleanup_in_subflow_is_rejected() {
        let source = workflow("step seen = call inner()").replace(
            "afl 1\n",
            "afl 1
subflow inner() -> Bool {
  cleanup(on: always) { let witness = true }
  emit true
}
",
        );
        let err = crate::compile("cleanup.afl", &source).err().unwrap();
        assert_eq!(err.diagnostics[0].code, "E0301");
        assert!(err.diagnostics[0].message.contains("cleanup is only"));
    }

    #[test]
    fn cleanup_at_workflow_root_is_allowed() {
        let source = workflow("cleanup(on: always) { let witness = true }");
        crate::compile("cleanup.afl", &source).unwrap();
    }

    #[test]
    fn cleanup_in_branch_arm_is_allowed() {
        let source = workflow(
            "step checked = branch true {
    true => {
      cleanup(on: always) { let witness = true }
      emit true
    }
    else => { emit false }
  }",
        );
        crate::compile("cleanup.afl", &source).unwrap();
    }
}
