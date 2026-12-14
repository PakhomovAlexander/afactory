use std::collections::{BTreeMap, BTreeSet};

use afl_lang::{Span, ast::*};
use serde_json::{Value as Json, json};

use crate::catalog;
use crate::compiler::{Compiler, duration, integer, only, path_text, properties, required};
use crate::model::{Bound, Scope};
use crate::{Result, Trust, Type, Value, error};

pub const ISSUE_GRANT_OP: &str = "@std/control@1.issue_grant@1";

#[derive(Clone, Debug)]
pub(crate) struct GrantBinding {
    pub targets: Vec<String>,
    pub scope_types: BTreeMap<String, Type>,
}

impl<'s> Compiler<'s> {
    pub(crate) fn grant_step(
        &mut self,
        scope: &mut Scope,
        path: &str,
        args: &'s [Argument<'s>],
        props: &'s [Property<'s>],
        span: Span,
    ) -> Result<(Value, Bound)> {
        if scope.pure || scope.restrict_decisions {
            return Err(error(
                "E0701",
                span,
                "grants cannot be issued in pure, hook, cleanup, or obligation blocks",
            ));
        }

        let authority_expr = parse_grant_authority_arg(args, span)?;
        let props = properties(props)?;
        only(&props, &["scope", "targets", "max_sends", "expires"])?;

        let scope_expr = required(&props, "scope", span, "E0401")?;
        let ExpressionKind::Record(scope_props) = &scope_expr.kind else {
            return Err(error(
                "E0401",
                scope_expr.span,
                "grant scope must be a non-empty record of verified resource bindings",
            ));
        };
        if scope_props.is_empty() {
            return Err(error(
                "E0401",
                scope_expr.span,
                "grant scope must bind at least one resource key",
            ));
        }
        let mut scope_values = BTreeMap::new();
        let mut scope_types = BTreeMap::new();
        for prop in scope_props {
            let key = prop.kind.name.kind;
            let value = self.expr(scope, &prop.kind.value)?;
            if !value.ty.bindable() {
                return Err(error(
                    "E0506",
                    prop.kind.value.span,
                    "grant scope value must be bindable",
                ));
            }
            let verified = value.trust.meet(scope.pc).satisfies(Trust::VerifiedOp)
                || value
                    .within
                    .as_deref()
                    .is_some_and(|allowlist| allowlist.starts_with("policy."));
            if !verified {
                return Err(error(
                    "E0401",
                    prop.kind.value.span,
                    format!("grant scope `{key}` requires VerifiedOp trust"),
                ));
            }
            if scope_values.contains_key(key) {
                return Err(error(
                    "E0102",
                    prop.kind.name.span,
                    format!("duplicate grant scope key `{key}`"),
                ));
            }
            scope_types.insert(key.to_owned(), value.ty.clone());
            scope_values.insert(key.to_owned(), value);
        }

        let targets_expr = required(&props, "targets", span, "E0201")?;
        let ExpressionKind::List(target_items) = &targets_expr.kind else {
            return Err(error(
                "E0201",
                targets_expr.span,
                "grant targets must be a list of versioned operations",
            ));
        };
        if target_items.is_empty() {
            return Err(error(
                "E0201",
                targets_expr.span,
                "grant targets must list at least one operation",
            ));
        }
        let mut targets = Vec::with_capacity(target_items.len());
        let mut seen_targets = BTreeSet::new();
        for item in target_items {
            let ExpressionKind::Operation(op_ref) = &item.kind else {
                return Err(error(
                    "E0201",
                    item.span,
                    "grant target must be a versioned operation reference",
                ));
            };
            let (pkg, name, version) = self.operation_ref(op_ref)?;
            if catalog::operation(pkg, &name, &version).is_none() {
                return Err(error("E0201", item.span, "unknown grant target operation"));
            }
            let id = format!("{pkg}.{name}@{version}");
            if !seen_targets.insert(id.clone()) {
                return Err(error(
                    "E0102",
                    item.span,
                    format!("duplicate grant target `{id}`"),
                ));
            }
            targets.push(id);
        }

        let max_sends_expr = required(&props, "max_sends", span, "E0701")?;
        let (max_sends_val, max_sends_upper) = self.grant_max_sends(scope, max_sends_expr)?;

        let expires_expr = required(&props, "expires", span, "E0702")?;
        let expires_ms = duration(expires_expr)?;

        let authority_json = self.resolve_grant_authority(
            scope,
            authority_expr,
            &targets,
            &scope_values,
            &max_sends_val,
            expires_ms,
            span,
        )?;

        let wait_ms = if authority_json["kind"] == "all_of" {
            expires_ms
        } else {
            0
        };
        let step_name = path.rsplit('/').next().unwrap_or(path);
        self.emit(
            path,
            "grant",
            json!({
                "name": step_name,
                "authority": authority_json,
                "scope": scope_values,
                "targets": targets,
                "max_sends": max_sends_val,
                "max_sends_upper_bound": max_sends_upper,
                "expires_ms": expires_ms,
            }),
            span,
        )?;

        scope.grants.insert(
            path.to_owned(),
            GrantBinding {
                targets,
                scope_types,
            },
        );
        let mut value = Value::new(Type::Grant, Trust::VerifiedOp, json!({"ref": path}));
        value.grant = Some(path.to_owned());
        Ok((
            value,
            Bound {
                wait_ms,
                ..Bound::default()
            },
        ))
    }

    fn grant_max_sends(
        &mut self,
        scope: &mut Scope,
        expr: &'s Expression<'s>,
    ) -> Result<(Value, u64)> {
        if let Some(n) = integer(expr) {
            if n == 0 {
                return Err(error("E0701", expr.span, "grant max_sends must be >= 1"));
            }
            let value = Value::new(Type::scalar("Int"), Trust::Top, json!({"literal": n}));
            return Ok((value, n));
        }
        let value = self.expected_expr(scope, expr, &Type::scalar("Int"))?;
        if value.trust != Trust::PolicyLiteral {
            return Err(error(
                "E0701",
                expr.span,
                "grant max_sends must be a positive literal or bounded policy integer",
            ));
        }
        let Some((lo, hi)) = value.range else {
            return Err(error(
                "E0701",
                expr.span,
                "grant max_sends policy integer requires an explicit positive range",
            ));
        };
        if lo < 1 || hi < lo {
            return Err(error(
                "E0701",
                expr.span,
                "grant max_sends policy range must have lower bound >= 1",
            ));
        }
        Ok((value, hi as u64))
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_grant_authority(
        &mut self,
        scope: &mut Scope,
        authority_expr: &'s Expression<'s>,
        targets: &[String],
        scope_values: &BTreeMap<String, Value>,
        max_sends_val: &Value,
        expires_ms: u64,
        span: Span,
    ) -> Result<Json> {
        if let ExpressionKind::AllOf(group_path) = &authority_expr.kind {
            let group = self.named_owner_group(scope, &path_text(group_path), group_path.span)?;
            return Ok(json!({
                "kind": "all_of",
                "group": group,
            }));
        }
        if let Ok(group) = self.owner_group(scope, authority_expr) {
            return Ok(json!({
                "kind": "owner_group",
                "group": group,
            }));
        }
        let value = self.expr(scope, authority_expr)?;
        if value.ty == Type::Receipt && value.receipt.is_some() {
            let targets_value = Value::new(
                Type::list(Type::scalar("Text")),
                Trust::Top,
                json!({"list": targets.iter().map(|t| json!({"literal": t})).collect::<Vec<_>>()}),
            );
            let scope_record = Value::record(scope_values.clone());
            let expires_value = Value::new(
                Type::scalar("Duration"),
                Trust::Top,
                json!({"literal": expires_ms}),
            );
            let consumer_args = BTreeMap::from([
                ("targets".to_owned(), targets_value),
                ("scope".to_owned(), scope_record),
                ("max_sends".to_owned(), max_sends_val.clone()),
                ("expires".to_owned(), expires_value),
            ]);
            self.consume(scope, &value, ISSUE_GRANT_OP, &consumer_args, false, span)?;
            return Ok(json!({
                "kind": "receipt",
                "receipt": {"ref": value.receipt},
            }));
        }
        Err(error(
            "E0406",
            authority_expr.span,
            "grant authority must be a pinned owner group, all of group, or decision receipt",
        ))
    }
}

fn parse_grant_authority_arg<'s>(
    args: &'s [Argument<'s>],
    span: Span,
) -> Result<&'s Expression<'s>> {
    match args {
        [arg] => match &arg.kind {
            ArgumentKind::Positional(expr) => Ok(expr),
            ArgumentKind::Named(prop) if prop.name.kind == "authority" => Ok(&prop.value),
            ArgumentKind::Named(prop) => Err(error(
                "E0201",
                prop.name.span,
                format!("unsupported grant argument `{}`", prop.name.kind),
            )),
        },
        [] => Err(error(
            "E0406",
            span,
            "grant requires an explicit authority argument",
        )),
        _ => Err(error(
            "E0201",
            span,
            "grant accepts a single authority argument",
        )),
    }
}
