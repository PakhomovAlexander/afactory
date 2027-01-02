use std::collections::{BTreeMap, BTreeSet};

use afl_lang::{Span, ast::*};
use serde_json::{Value as Json, json};

use crate::authority::{DecisionRequest, list};
use crate::catalog::{self, AGENT};
use crate::compiler::{
    Compiler, Props, check_range, duration, expect, insert, integer, only, properties, required,
    string, type_range,
};
use crate::model::{Bound, Scope};
use crate::{Result, Trust, Type, Value, error};

pub(crate) const TIMING: &[&str] = &[
    "timeout",
    "retries",
    "retry_backoff",
    "cancel_grace",
    "reconcile_timeout",
    "suspend_timeout",
    "execution_mode",
];
pub(crate) const AGENT_PROPS: &[&str] = &[
    "provider",
    "model",
    "role",
    "placement",
    "read_only",
    "workspace_access",
    "filesystem_access",
    "tools",
    "accepts",
    "memory",
    "result_schema",
    "timeout",
    "retries",
    "retry_backoff",
    "cancel_grace",
    "reconcile_timeout",
    "agent",
    "context",
    "input",
];

pub(crate) fn validate_timing(props: &Props<'_>) -> Result<()> {
    for key in TIMING {
        if let Some(expr) = props.get(key) {
            if *key == "retries" {
                integer(expr).ok_or_else(|| {
                    error("E0702", expr.span, "expected finite nonnegative retries")
                })?;
            } else if *key == "execution_mode" {
                parse_execution_mode(expr)?;
            } else {
                duration(expr)?;
            }
        }
    }
    Ok(())
}

fn parse_execution_mode(expr: &Expression<'_>) -> Result<Option<&'static str>> {
    let mode = string(expr).or_else(|| match &expr.kind {
        ExpressionKind::Name(name) => Some(name.kind.to_owned()),
        _ => None,
    });
    match mode.as_deref() {
        Some("sync") => Ok(None),
        Some("suspend_wait") => Ok(Some("suspend_wait")),
        _ => Err(error(
            "E0201",
            expr.span,
            "execution_mode must be \"sync\" or \"suspend_wait\"",
        )),
    }
}

fn parse_filesystem_access(expr: &Expression<'_>) -> Result<&'static str> {
    match name_value(expr)? {
        "none" => Ok("none"),
        "read_only" => Ok("read_only"),
        "read_write" => Ok("read_write"),
        _ => Err(error(
            "E0201",
            expr.span,
            "filesystem_access must be none, read_only, or read_write",
        )),
    }
}

pub fn is_nfc_path(path: &str) -> bool {
    unicode_normalization::is_nfc(path)
}

pub fn unicode_case_fold(input: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    let mut out = String::with_capacity(input.len());
    for ch in input.nfc() {
        match ch {
            '\u{00DF}' | '\u{1E9E}' => out.push_str("ss"),
            '\u{0130}' => out.push_str("i\u{0307}"),
            '\u{0149}' => out.push_str("\u{02BC}n"),
            '\u{017F}' => out.push('s'),
            '\u{00B5}' => out.push('\u{03BC}'),
            '\u{03C2}' => out.push('\u{03C3}'),
            '\u{0390}' => out.push_str("\u{03B9}\u{0308}\u{0301}"),
            '\u{03B0}' => out.push_str("\u{03C5}\u{0308}\u{0301}"),
            '\u{01F0}' => out.push_str("j\u{030C}"),
            '\u{FB00}' => out.push_str("ff"),
            '\u{FB01}' => out.push_str("fi"),
            '\u{FB02}' => out.push_str("fl"),
            '\u{FB03}' => out.push_str("ffi"),
            '\u{FB04}' => out.push_str("ffl"),
            '\u{FB05}' | '\u{FB06}' => out.push_str("st"),
            other => {
                for lower in other.to_lowercase() {
                    out.push(lower);
                }
            }
        }
    }
    out.nfc().collect()
}

#[cfg(test)]
mod case_fold_tests {
    use super::unicode_case_fold;

    #[test]
    fn folds_expanding_unicode_case_collisions() {
        assert_eq!(unicode_case_fold("Straße"), unicode_case_fold("STRASSE"));
        assert_eq!(unicode_case_fold("STRAẞE"), unicode_case_fold("strasse"));
        assert_eq!(unicode_case_fold("ﬁle"), unicode_case_fold("FILE"));
    }
}

fn validate_nfc_relative_posix_path(path: &str, span: Span) -> Result<()> {
    if path.is_empty() || path.starts_with('/') || path.ends_with('/') {
        return Err(error(
            "E0201",
            span,
            format!(
                "filesystem path `{path}` must be a non-empty relative POSIX path without leading or trailing `/`"
            ),
        ));
    }
    if path.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(error(
            "E0201",
            span,
            format!("filesystem path `{path}` contains NUL or control characters"),
        ));
    }
    if !unicode_normalization::is_nfc(path) {
        return Err(error(
            "E0201",
            span,
            format!("filesystem path `{path}` must be NFC-normalized"),
        ));
    }
    for seg in path.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(error(
                "E0201",
                span,
                format!("filesystem path `{path}` must not contain empty, `.`, or `..` segments"),
            ));
        }
    }
    Ok(())
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

pub(crate) fn named<'s>(args: &'s [Argument<'s>]) -> Result<Props<'s>> {
    let mut props = Props::new();
    for arg in args {
        let ArgumentKind::Named(prop) = &arg.kind else {
            return Err(error("E0201", arg.span, "expected a named argument"));
        };
        insert(&mut props, &prop.name, &prop.value)?;
    }
    Ok(props)
}

fn name_value<'a>(expr: &Expression<'a>) -> Result<&'a str> {
    match &expr.kind {
        ExpressionKind::Name(name) => Ok(name.kind),
        _ => Err(error("E0201", expr.span, "expected a name")),
    }
}

#[derive(serde::Serialize)]
pub(crate) struct Timing {
    timeout_ms: u64,
    retries: u64,
    retry_backoff_ms: u64,
    cancel_grace_ms: u64,
    reconcile_timeout_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    execution_mode: Option<&'static str>,
    #[serde(skip_serializing_if = "is_zero")]
    suspend_timeout_ms: u64,
    #[serde(skip_serializing_if = "is_zero")]
    reconcile_active_bound_ms: u64,
    #[serde(skip_serializing_if = "is_zero")]
    initiate_active_bound_ms: u64,
}

impl Timing {
    pub(crate) fn new(
        props: &Props<'_>,
        span: Span,
        reconcile: bool,
        restrict_suspend_wait: bool,
        implicit_suspend: bool,
    ) -> Result<Self> {
        validate_timing(props)?;
        let timeout_ms = duration(required(props, "timeout", span, "E0702")?)?;
        let time = |name| props.get(name).map(|expr| duration(expr)).transpose();
        let execution_mode = props
            .get("execution_mode")
            .map(|expr| parse_execution_mode(expr))
            .transpose()?
            .unwrap_or_else(|| implicit_suspend.then_some("suspend_wait"));
        let is_suspend_wait = execution_mode == Some("suspend_wait");
        if is_suspend_wait && restrict_suspend_wait {
            return Err(error(
                "E0701",
                span,
                "suspend_wait is forbidden for synchronous-only operations and in hooks, cleanups, obligations, and pure blocks",
            ));
        }
        let suspend_timeout_ms = if is_suspend_wait {
            duration(required(props, "suspend_timeout", span, "E0702")?)?
        } else if props.contains_key("suspend_timeout") {
            return Err(error(
                "E0702",
                span,
                "suspend_timeout requires execution_mode = \"suspend_wait\"",
            ));
        } else {
            0
        };
        if !reconcile && props.contains_key("reconcile_timeout") {
            return Err(error(
                "E0702",
                span,
                "reconcile_timeout requires a reconcilable operation",
            ));
        }
        let retries = props
            .get("retries")
            .and_then(|expr| integer(expr))
            .unwrap_or(0);
        let retry_backoff_ms = time("retry_backoff")?.unwrap_or(0);
        let cancel_grace_ms = time("cancel_grace")?.unwrap_or(0);
        let reconcile_timeout_ms = if reconcile {
            time("reconcile_timeout")?.unwrap_or(timeout_ms)
        } else {
            0
        };
        let overflow = || error("E0701", span, "attempt time bound overflow");
        let attempts = retries.checked_add(1).ok_or_else(overflow)?;
        let reconcile_per_attempt = if reconcile_timeout_ms > 0 {
            reconcile_timeout_ms
                .checked_add(cancel_grace_ms)
                .ok_or_else(overflow)?
        } else {
            0
        };
        let reconcile_active_bound_ms = if is_suspend_wait {
            attempts
                .checked_mul(reconcile_per_attempt)
                .ok_or_else(overflow)?
        } else {
            0
        };
        let initiate_active_bound_ms = if is_suspend_wait {
            timeout_ms
                .checked_mul(attempts)
                .and_then(|t| {
                    retries
                        .checked_mul(retry_backoff_ms)
                        .and_then(|b| t.checked_add(b))
                })
                .and_then(|t| {
                    retries
                        .checked_mul(reconcile_per_attempt)
                        .and_then(|r| t.checked_add(r))
                })
                .ok_or_else(overflow)?
        } else {
            0
        };
        Ok(Self {
            timeout_ms,
            retries,
            retry_backoff_ms,
            cancel_grace_ms,
            reconcile_timeout_ms,
            execution_mode,
            suspend_timeout_ms,
            reconcile_active_bound_ms,
            initiate_active_bound_ms,
        })
    }

    pub(crate) fn bound(&self, span: Span, agent: bool) -> Result<Bound> {
        let overflow = || error("E0701", span, "attempt time bound overflow");
        let attempts = self.retries.checked_add(1).ok_or_else(overflow)?;
        let per_attempt = self
            .timeout_ms
            .checked_add(self.cancel_grace_ms)
            .and_then(|time| time.checked_add(self.reconcile_timeout_ms))
            .and_then(|time| {
                time.checked_add(if self.reconcile_timeout_ms > 0 {
                    self.cancel_grace_ms
                } else {
                    0
                })
            })
            .ok_or_else(overflow)?;
        let active_ms = attempts
            .checked_mul(per_attempt)
            .and_then(|all| {
                self.retries
                    .checked_mul(self.retry_backoff_ms)
                    .and_then(|retry| all.checked_add(retry))
            })
            .ok_or_else(overflow)?;
        Ok(Bound {
            active_ms,
            wait_ms: self.suspend_timeout_ms,
            agent_attempts: if agent { attempts } else { 0 },
            ..Bound::default()
        })
    }
}

impl<'s> Compiler<'s> {
    pub(crate) fn step(
        &mut self,
        scope: &mut Scope,
        path: &str,
        step: &'s Step<'s>,
    ) -> Result<(Value, Bound)> {
        let (result, bound) = self.step_inner(scope, path, step)?;
        let invocation = Bound {
            steps: 1 + u64::from(self.spans.contains_key(&format!("{path}/approval"))),
            ..Bound::default()
        };
        Ok((result, bound.add(invocation, step.span)?))
    }

    fn step_inner(
        &mut self,
        scope: &mut Scope,
        path: &str,
        step: &'s Step<'s>,
    ) -> Result<(Value, Bound)> {
        match &step.kind {
            StepKind::Call {
                target,
                args,
                approval,
            } => {
                let props = named(args)?;
                if target.kind.path.kind.len() == 1 && target.kind.version.is_none() {
                    if approval.is_some() {
                        return Err(error(
                            "E0506",
                            step.span,
                            "subflow calls cannot consume approvals",
                        ));
                    }
                    return self.subflow(
                        scope,
                        path,
                        target.kind.path.kind[0].kind,
                        &props,
                        step.span,
                    );
                }
                if target.kind.version.is_none()
                    && let [mem, op] = target.kind.path.kind.as_slice()
                    && let Some(binding) = scope.memories.get(mem.kind).cloned()
                {
                    if approval.is_some() {
                        return Err(error(
                            "E0506",
                            step.span,
                            "memory operations cannot consume approvals",
                        ));
                    }
                    return self.memory_call(scope, path, &binding, op.kind, props, step.span);
                }
                self.call(scope, path, target, props, approval.as_ref(), step.span)
            }
            StepKind::Run(args) => self.run(scope, path, named(args)?, step.span),
            StepKind::Decide(props) => self.decide(
                scope,
                path,
                DecisionRequest {
                    props: properties(props)?,
                    approval: None,
                    span: step.span,
                },
                None,
            ),
            StepKind::Grant { args, properties } => {
                self.grant_step(scope, path, args, properties, step.span)
            }
            _ => self.control_step(scope, path, step),
        }
    }

    pub(crate) fn operation_ref(
        &self,
        target: &OperationRef<'_>,
    ) -> Result<(&str, String, String)> {
        let [alias, op] = target.path.kind.as_slice() else {
            return Err(error(
                "E0201",
                target.path.span,
                "expected imported_alias.operation",
            ));
        };
        let package = self
            .imports
            .get(alias.kind)
            .ok_or_else(|| error("E0201", alias.span, "unknown operation import"))?;
        if catalog::deferred(&format!("{package}.{}", op.kind)) {
            return Err(error(
                "E0901",
                target.path.span,
                "operation is deferred beyond RC1",
            ));
        }
        let version = target.version.as_ref().ok_or_else(|| {
            error(
                "E0201",
                target.path.span,
                "operation requires an exact version",
            )
        })?;
        Ok((package, op.kind.into(), version.kind.into()))
    }

    fn placement_pool(expr: &Expression<'_>) -> Result<String> {
        if let ExpressionKind::Postfix { base, suffixes } = &expr.kind
            && let (ExpressionKind::Name(root), [suffix]) = (&base.kind, suffixes.as_slice())
            && root.kind == "env"
            && let Postfix::Member(pool) = &suffix.kind
        {
            return Ok(pool.kind.into());
        }
        Err(error(
            "E0201",
            expr.span,
            "placement must reference env.<pool>",
        ))
    }

    fn call(
        &mut self,
        scope: &mut Scope,
        path: &str,
        target: &Node<OperationRef<'_>>,
        mut props: Props<'s>,
        approval: Option<&'s Node<Vec<Argument<'s>>>>,
        span: Span,
    ) -> Result<(Value, Bound)> {
        if path.split('/').count() > 128 {
            return Err(error("E0301", span, "structural path is too deep"));
        }
        let (package, name, version) = self.operation_ref(&target.kind)?;
        let package = package.to_owned();
        if package == AGENT && name == "run" && version == "1" && approval.is_none() {
            return self.run(scope, path, props, span);
        }
        if package == AGENT && name == "triage_untrusted" && version == "1" {
            return self.triage_untrusted(scope, path, props, approval, span);
        }
        if package == catalog::CONTROL && name == "spawn_subrun" && version == "1" {
            return self.spawn_subrun(scope, path, props, approval, span);
        }
        let op = catalog::operation(&package, &name, &version)
            .ok_or_else(|| error("E0201", target.span, "unknown RC1 operation or version"))?;
        let id = format!("{package}.{name}@{version}");
        let mut timing = self.defaults.get(&package).cloned().unwrap_or_default();
        for key in TIMING {
            if let Some(value) = props.remove(key) {
                timing.insert(key, value);
            }
        }
        let placement = props
            .remove("placement")
            .map(Self::placement_pool)
            .transpose()?;
        let endorsement = props.remove("endorse_with");
        let grant_expr = props.remove("grant");
        if grant_expr.is_some() && (endorsement.is_some() || approval.is_some()) {
            return Err(error(
                "E0506",
                span,
                "call cannot combine grant with endorse_with or with approval",
            ));
        }
        let allowed = op.args.iter().map(|(key, _)| *key).collect::<Vec<_>>();
        only(&props, &allowed)?;
        let mut args = BTreeMap::new();
        // BTreeMap order is deterministic. Accumulate all potentially trapping argument
        // labels before deriving the trust of the call or its completion.
        for &(key, kind) in op.args {
            let value = match props.get(key) {
                None if op.optional.contains(&key) => continue,
                None => {
                    return Err(error(
                        "E0201",
                        span,
                        format!("missing business argument `{key}` for {id}"),
                    ));
                }
                Some(expr) if package == catalog::NOTIFY && key == "recipient" => {
                    self.notify_recipient(scope, expr)?
                }
                Some(expr) if package == catalog::GIT && name == "open_pr" && key == "summary" => {
                    let value = self.expr(scope, expr)?;
                    if value.ty != Type::scalar("Text") && value.ty != Type::scalar("Digest") {
                        expect(&value, &Type::scalar("Text"), expr.span)?;
                    }
                    value
                }
                Some(expr) => self.expected_expr(scope, expr, &catalog::ty(kind))?,
            };
            if !value.ty.bindable() && value.ty != Type::Group {
                return Err(error("E0506", span, "unsupported business argument type"));
            }
            args.insert(key.into(), value);
        }
        if op.observation
            && let Some(repo) = args.get("repo").or_else(|| args.get("repo_ref"))
            && !repo.trust.meet(scope.pc).satisfies(Trust::VerifiedOp)
            && repo.within.as_deref() != Some("policy.allowed_repos")
        {
            return Err(error(
                "E0401",
                span,
                "credentialed repo requires VerifiedOp or within policy.allowed_repos",
            ));
        }
        if !op.attested_independent_of.is_empty()
            && let Some(repo) = args.get("repo").or_else(|| args.get("repo_ref"))
            && !repo.trust.satisfies(Trust::VerifiedOp)
            && repo.within.as_deref() != Some("policy.allowed_repos")
        {
            return Err(error(
                "E0401",
                span,
                "credentialed repo requires VerifiedOp or within policy.allowed_repos",
            ));
        }
        if package == catalog::GIT && name == "snapshot_repo" && version == "1" {
            let has_branch = args.contains_key("branch");
            let has_commit = args.contains_key("commit_sha");
            if has_branch == has_commit {
                return Err(error(
                    "E0201",
                    span,
                    "git.snapshot_repo@1 requires exactly one of `branch` or `commit_sha`",
                ));
            }
            if let Some(history_expr) = props.get("history")
                && let Some(history) = string(history_expr)
            {
                let valid = history == "none"
                    || history == "full"
                    || history
                        .strip_prefix("shallow:")
                        .and_then(|n| n.parse::<u32>().ok())
                        .is_some_and(|n| (1..=1024).contains(&n));
                if !valid {
                    return Err(error(
                        "E0201",
                        history_expr.span,
                        "git.snapshot_repo@1 `history` must be \"none\", \"full\", or \"shallow:N\" (1..=1024)",
                    ));
                }
            }
        }
        if op.observation
            && package == catalog::BENCH
            && let Some(metric) = args.get("metric")
            && !metric.trust.meet(scope.pc).satisfies(Trust::VerifiedOp)
            && metric.within.as_deref() != Some("policy.allowed_metrics")
        {
            return Err(error(
                "E0401",
                span,
                "benchmark metric requires VerifiedOp or within policy.allowed_metrics",
            ));
        }
        let (receipt, wait) = match (approval, endorsement) {
            (Some(approval), None) => {
                let Some((first, rest)) = approval.kind.split_first() else {
                    return Err(error("E0406", span, "approval requires an owner group"));
                };
                let ArgumentKind::Positional(group) = &first.kind else {
                    return Err(error(
                        "E0406",
                        first.span,
                        "first approval argument must name the owner group",
                    ));
                };
                let approval_path = format!("{path}/approval");
                let approval_span = approval.span;
                let (receipt, wait) = self.decide(
                    scope,
                    &approval_path,
                    DecisionRequest {
                        props: Props::new(),
                        approval: Some((group, named(rest)?)),
                        span: approval_span,
                    },
                    Some(&args),
                )?;
                self.emit(&format!("{approval_path}/require"), "require", json!({
                    "condition": {"binary": "receipt_is", "lhs": receipt.expression, "rhs": {"literal": "approve"}},
                    "failure": {"action": "cancel", "reason": {"literal": "approval declined"}}
                }), approval_span)?;
                self.edge(&approval_path, &format!("{approval_path}/require"));
                self.edge(&format!("{approval_path}/require"), path);
                scope.choices.insert(approval_path, "approve".into());
                (Some(receipt), wait)
            }
            (None, Some(expr)) => (Some(self.expr(scope, expr)?), Bound::default()),
            (None, None) => (None, Bound::default()),
            _ => {
                return Err(error(
                    "E0506",
                    span,
                    "call cannot specify both with approval and endorse_with",
                ));
            }
        };
        let grant_val = if let Some(expr) = grant_expr {
            let value = self.expr(scope, expr)?;
            let Some(grant_path) = value.grant.as_deref() else {
                return Err(error(
                    "E0401",
                    expr.span,
                    "grant argument must reference a bounded grant handle",
                ));
            };
            let binding = scope
                .grants
                .get(grant_path)
                .ok_or_else(|| error("E0401", expr.span, "unknown grant handle in scope"))?;
            if !binding.targets.contains(&id) {
                return Err(error(
                    "E0401",
                    expr.span,
                    format!("grant does not authorize target operation `{id}`"),
                ));
            }
            for (scope_key, scope_ty) in &binding.scope_types {
                let Some(arg_val) = args.get(scope_key) else {
                    return Err(error(
                        "E0401",
                        span,
                        format!("granted call omits scoped argument `{scope_key}`"),
                    ));
                };
                if !scope_ty.accepts(&arg_val.ty) {
                    return Err(error(
                        "E0401",
                        span,
                        format!("granted call argument `{scope_key}` type mismatches grant scope"),
                    ));
                }
            }
            Some((
                grant_path.to_owned(),
                value,
                binding
                    .scope_types
                    .keys()
                    .cloned()
                    .collect::<std::collections::BTreeSet<_>>(),
            ))
        } else {
            None
        };
        let effective_pc = if let Some(receipt) = &receipt {
            self.consume(scope, receipt, &id, &args, op.exclusion, span)?;
            Trust::HumanSigned
        } else if grant_val.is_some() {
            Trust::VerifiedOp
        } else {
            scope.pc
        };
        if !effective_pc.satisfies(op.min_pc) || op.exclusion && receipt.is_none() {
            return Err(error(
                "E0401",
                span,
                format!("{id} requires verified control or an exact decision endorsement"),
            ));
        }
        if receipt.is_none()
            && op.min_pc == Trust::VerifiedOp
            && args.iter().any(|(key, value)| {
                let grant_scoped = grant_val
                    .as_ref()
                    .is_some_and(|(_, _, scope_keys)| scope_keys.contains(key));
                !grant_scoped && !value.trust.meet(scope.pc).satisfies(Trust::VerifiedOp)
            })
        {
            return Err(error(
                "E0401",
                span,
                format!("{id} requires verified business arguments"),
            ));
        }
        let args_trust = if receipt.is_some() {
            Trust::HumanSigned
        } else {
            args.iter()
                .filter(|(key, _)| {
                    !grant_val
                        .as_ref()
                        .is_some_and(|(_, _, scope_keys)| scope_keys.contains(*key))
                })
                .fold(Trust::Top, |trust, (_, value)| trust.meet(value.trust))
        };
        let observation_attested =
            op.observation && self.trust.is_none_or(|trust| trust.allows_observation(&id));
        let attestation_kind = catalog::attestation_kind(&id);
        let independent_attested = !op.attested_independent_of.is_empty()
            && self
                .trust
                .is_none_or(|trust| trust.allows_attestation(&id, attestation_kind));
        let package_ceiling = self
            .trust
            .and_then(|trust| trust.max_output_trust(&id))
            .unwrap_or(Trust::Top);
        let non_candidate_args_trust = if !op.attested_independent_of.is_empty() {
            if receipt.is_some() {
                Trust::HumanSigned
            } else {
                args.iter()
                    .filter(|(key, _)| !op.attested_independent_of.contains(&key.as_str()))
                    .fold(Trust::Top, |trust, (_, value)| trust.meet(value.trust))
            }
        } else {
            args_trust
        };
        let completion_inputs = if observation_attested && receipt.is_none() {
            let repo_discharged = args
                .get("repo")
                .or_else(|| args.get("repo_ref"))
                .is_some_and(|repo| repo.within.as_deref() == Some("policy.allowed_repos"));
            let metric_discharged = package == catalog::BENCH
                && args.get("metric").is_some_and(|metric| {
                    metric.within.as_deref() == Some("policy.allowed_metrics")
                });
            if repo_discharged || metric_discharged {
                args.iter()
                    .filter(|(key, _)| {
                        !(repo_discharged && matches!(key.as_str(), "repo" | "repo_ref")
                            || metric_discharged && key.as_str() == "metric")
                    })
                    .fold(scope.pc, |trust, (_, value)| trust.meet(value.trust))
            } else {
                args_trust
            }
        } else {
            args_trust
        };
        let field_values = op
            .fields
            .iter()
            .map(|&(name, kind)| {
                let trust = if op.observation {
                    if observation_attested && op.verified_fields.contains(&name) {
                        if id == "@af/bench@1.run_suite@1" {
                            Trust::VerifiedOp
                                .meet(effective_pc)
                                .meet(package_ceiling)
                                .meet(completion_inputs)
                        } else {
                            Trust::VerifiedOp.meet(effective_pc)
                        }
                    } else {
                        Trust::Untrusted
                    }
                } else if !op.attested_independent_of.is_empty() {
                    if independent_attested && op.verified_fields.contains(&name) {
                        Trust::VerifiedOp
                            .meet(effective_pc)
                            .meet(package_ceiling)
                            .meet(non_candidate_args_trust)
                    } else {
                        Trust::TaskOutput.meet(effective_pc).meet(args_trust)
                    }
                } else {
                    op.completion.meet(effective_pc).meet(args_trust)
                };
                (
                    name.into(),
                    Value::new(catalog::ty(kind), trust, Json::Null),
                )
            })
            .collect();
        let result = Value::record(field_values).reference(path);
        let timing = Timing::new(
            &timing,
            span,
            op.reconcile,
            scope.restrict_decisions || scope.pure,
            op.suspend_wait,
        )?;
        let bound = timing.bound(span, false)?.add(wait, span)?;
        let completion = if op.observation && !observation_attested {
            Trust::Untrusted
        } else if id == "@af/bench@1.run_suite@1" {
            Trust::VerifiedOp
                .meet(package_ceiling)
                .meet(effective_pc)
                .meet(completion_inputs)
        } else {
            op.completion.meet(completion_inputs)
        };
        let mut operands = json!({
            "operation": id, "args": args, "timing": timing, "endorse_with": receipt.map(|v| v.expression),
            "pc_entry": effective_pc, "completion": completion, "result_type": result.ty,
        });
        if let Some((grant_path, grant_value, _)) = grant_val {
            operands["grant"] = grant_value.expression;
            operands["grant_path"] = json!(grant_path);
        }
        if !op.attested_independent_of.is_empty() {
            operands["attested_independent_of"] = json!(op.attested_independent_of);
            operands["attestation_backed_by"] = json!("harness_integrity_digest");
            operands["attested_fields"] = json!(op.verified_fields);
        }
        if let Some(pool) = placement {
            operands["placement"] = json!(format!("env.{pool}"));
        }
        self.emit(path, "call", operands, span)?;
        self.depend_on_completion(scope, completion, false);
        Ok((result, bound))
    }

    fn triage_untrusted(
        &mut self,
        scope: &mut Scope,
        path: &str,
        mut props: Props<'s>,
        approval: Option<&'s Node<Vec<Argument<'s>>>>,
        span: Span,
    ) -> Result<(Value, Bound)> {
        const ID: &str = "@std/agent@1.triage_untrusted@1";
        let mut timing = self.defaults.get(AGENT).cloned().unwrap_or_default();
        for key in TIMING {
            if let Some(value) = props.remove(key) {
                timing.insert(key, value);
            }
        }
        let endorsement = props.remove("endorse_with");
        if props.is_empty() {
            return Err(error(
                "E0201",
                span,
                format!("{ID} requires at least one business argument"),
            ));
        }
        let mut args = BTreeMap::new();
        for (key, expr) in props {
            let value = self.expr(scope, expr)?;
            if !value.ty.bindable() {
                return Err(error(
                    "E0506",
                    expr.span,
                    "unsupported business argument type",
                ));
            }
            args.insert(key.into(), value);
        }
        let (receipt, wait) = match (approval, endorsement) {
            (Some(approval), None) => {
                let Some((first, rest)) = approval.kind.split_first() else {
                    return Err(error("E0406", span, "approval requires an owner group"));
                };
                let ArgumentKind::Positional(group) = &first.kind else {
                    return Err(error(
                        "E0406",
                        first.span,
                        "first approval argument must name the owner group",
                    ));
                };
                let approval_path = format!("{path}/approval");
                let approval_span = approval.span;
                let (receipt, wait) = self.decide(
                    scope,
                    &approval_path,
                    DecisionRequest {
                        props: Props::new(),
                        approval: Some((group, named(rest)?)),
                        span: approval_span,
                    },
                    Some(&args),
                )?;
                self.emit(&format!("{approval_path}/require"), "require", json!({
                    "condition": {"binary": "receipt_is", "lhs": receipt.expression, "rhs": {"literal": "approve"}},
                    "failure": {"action": "cancel", "reason": {"literal": "approval declined"}}
                }), approval_span)?;
                self.edge(&approval_path, &format!("{approval_path}/require"));
                self.edge(&format!("{approval_path}/require"), path);
                scope.choices.insert(approval_path, "approve".into());
                (receipt, wait)
            }
            (None, Some(expr)) => (self.expr(scope, expr)?, Bound::default()),
            (None, None) => {
                return Err(error(
                    "E0401",
                    span,
                    format!("{ID} requires an exact decision endorsement"),
                ));
            }
            (Some(_), Some(_)) => {
                return Err(error(
                    "E0506",
                    span,
                    "call cannot specify both with approval and endorse_with",
                ));
            }
        };
        self.consume(scope, &receipt, ID, &args, false, span)?;
        let effective_pc = Trust::HumanSigned;
        let mut field_values = BTreeMap::new();
        let mut promoted_fields = BTreeMap::new();
        for (arg_name, value) in &args {
            let out_name = if arg_name == "host_owner" && value.ty == Type::scalar("Principal") {
                "verified_host".to_owned()
            } else {
                arg_name.clone()
            };
            let promotable = catalog::is_promotable_triage_type(&value.ty);
            let trust = if promotable {
                promoted_fields.insert(out_name.clone(), arg_name.clone());
                Trust::VerifiedOp.meet(effective_pc)
            } else {
                Trust::TaskOutput.meet(effective_pc)
            };
            if field_values
                .insert(out_name, Value::new(value.ty.clone(), trust, Json::Null))
                .is_some()
            {
                return Err(error("E0102", span, format!("duplicate {ID} output field")));
            }
        }
        let result = Value::record(field_values).reference(path);
        let timing = Timing::new(&timing, span, false, true, false)?;
        let bound = timing.bound(span, false)?.add(wait, span)?;
        let completion = Trust::VerifiedOp;
        self.emit(
            path,
            "call",
            json!({
                "operation": ID,
                "args": args,
                "timing": timing,
                "endorse_with": receipt.expression,
                "pc_entry": effective_pc,
                "completion": completion,
                "result_type": result.ty,
                "promoted_fields": promoted_fields,
            }),
            span,
        )?;
        self.depend_on_completion(scope, completion, false);
        Ok((result, bound))
    }

    fn spawn_subrun(
        &mut self,
        scope: &mut Scope,
        path: &str,
        props: Props<'s>,
        approval: Option<&'s Node<Vec<Argument<'s>>>>,
        span: Span,
    ) -> Result<(Value, Bound)> {
        if scope.restrict_decisions {
            return Err(error(
                "E0701",
                span,
                "spawn_subrun is forbidden in cleanup or hook blocks",
            ));
        }
        if approval.is_some() || props.contains_key("endorse_with") {
            return Err(error(
                "E0506",
                span,
                "spawn_subrun cannot consume approvals directly",
            ));
        }
        only(
            &props,
            &[
                "target",
                "pin_digest",
                "inputs",
                "depth",
                "child_max_subrun_depth",
                "child_max_active_wall",
                "child_max_wall",
                "child_admission_wait",
                "parent_slot_reacquire_wait",
                "timeout",
                "authority_ops",
                "child_cost_usd",
            ],
        )?;
        let workflow_expr = required(&props, "target", span, "E0201")?;
        let workflow_name = string(workflow_expr)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                error(
                    "E0201",
                    workflow_expr.span,
                    "spawn_subrun `target` must be a non-empty string literal",
                )
            })?;
        if workflow_name == self.current_workflow {
            return Err(error(
                "E0701",
                workflow_expr.span,
                "spawn_subrun must statically pin an acyclic child workflow",
            ));
        }
        let workflow_val = Value::new(
            Type::scalar("Text"),
            Trust::PolicyLiteral,
            json!({"literal": workflow_name}),
        );

        let pin_expr = required(&props, "pin_digest", span, "E0201")?;
        let pin_val = if let Some(lit) = string(pin_expr) {
            let valid = lit
                .strip_prefix("sha256:")
                .is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()));
            if !valid {
                return Err(error(
                    "E0201",
                    pin_expr.span,
                    "spawn_subrun `pin_digest` literal must be `sha256:<64 hex>`",
                ));
            }
            Value::new(
                Type::scalar("Digest"),
                Trust::PolicyLiteral,
                json!({"literal": lit}),
            )
        } else {
            let value = self.expected_expr(scope, pin_expr, &Type::scalar("Digest"))?;
            if !value.trust.meet(scope.pc).satisfies(Trust::VerifiedOp) {
                return Err(error(
                    "E0401",
                    pin_expr.span,
                    "spawn_subrun `pin_digest` requires VerifiedOp or PolicyLiteral trust",
                ));
            }
            value
        };

        let inputs_val = if let Some(expr) = props.get("inputs") {
            let value = self.expr(scope, expr)?;
            if !matches!(value.ty, Type::Record(_)) || !value.ty.bindable() {
                return Err(error(
                    "E0506",
                    expr.span,
                    "spawn_subrun `inputs` must be a bindable record without receipts",
                ));
            }
            if value.escaped_entry_handle || value.ty.contains_entry_handle() {
                return Err(error(
                    "E0407",
                    expr.span,
                    "spawn_subrun `inputs` cannot pass an EntryHandle",
                ));
            }
            value
        } else {
            Value::record(BTreeMap::new())
        };

        let authority_ops_val = if let Some(expr) = props.get("authority_ops") {
            let value = self.expected_expr(scope, expr, &Type::list(Type::scalar("Text")))?;
            if !value.trust.meet(scope.pc).satisfies(Trust::VerifiedOp) {
                return Err(error(
                    "E0401",
                    expr.span,
                    "spawn_subrun `authority_ops` requires VerifiedOp or PolicyLiteral trust",
                ));
            }
            Some(value)
        } else {
            None
        };

        let depth = if let Some(expr) = props.get("depth") {
            let value = integer(expr).ok_or_else(|| {
                error(
                    "E0701",
                    expr.span,
                    "spawn_subrun `depth` must be an integer literal in 1..=4",
                )
            })?;
            if value == 0 || value > u64::from(crate::MAX_SUBRUN_DEPTH) {
                return Err(error(
                    "E0701",
                    expr.span,
                    format!(
                        "spawn_subrun depth {value} violates max_subrun_depth <= {}",
                        crate::MAX_SUBRUN_DEPTH
                    ),
                ));
            }
            value as u8
        } else {
            1
        };

        let child_max_subrun_depth = if let Some(expr) = props.get("child_max_subrun_depth") {
            let value = integer(expr).ok_or_else(|| {
                error(
                    "E0701",
                    expr.span,
                    "spawn_subrun `child_max_subrun_depth` must be a nonnegative integer literal",
                )
            })?;
            if value > u64::from(crate::MAX_SUBRUN_DEPTH) {
                return Err(error(
                    "E0701",
                    expr.span,
                    format!(
                        "spawn_subrun child_max_subrun_depth {value} exceeds max_subrun_depth {}",
                        crate::MAX_SUBRUN_DEPTH
                    ),
                ));
            }
            value as u8
        } else {
            0
        };

        let max_total_depth = depth.saturating_add(child_max_subrun_depth);
        if max_total_depth > crate::MAX_SUBRUN_DEPTH {
            return Err(error(
                "E0701",
                span,
                format!(
                    "spawn_subrun total nesting depth {max_total_depth} exceeds max_subrun_depth {}",
                    crate::MAX_SUBRUN_DEPTH
                ),
            ));
        }

        let child_max_active_wall_ms =
            duration(required(&props, "child_max_active_wall", span, "E0702")?)?;
        let child_max_wall_ms = duration(required(&props, "child_max_wall", span, "E0702")?)?;
        if child_max_wall_ms < child_max_active_wall_ms {
            return Err(error(
                "E0701",
                span,
                "spawn_subrun `child_max_wall` must be >= `child_max_active_wall`",
            ));
        }
        let child_suspended_wall_ms = child_max_wall_ms - child_max_active_wall_ms;
        let child_admission_wait_ms =
            duration(required(&props, "child_admission_wait", span, "E0702")?)?;
        let parent_slot_reacquire_wait_ms = duration(required(
            &props,
            "parent_slot_reacquire_wait",
            span,
            "E0702",
        )?)?;
        let dispatch_timeout_ms = props
            .get("timeout")
            .map(|expr| duration(expr))
            .transpose()?
            .unwrap_or(0);
        let child_cost_usd = props
            .get("child_cost_usd")
            .map(|expr| {
                integer(expr).filter(|n| *n > 0).ok_or_else(|| {
                    error(
                        "E0701",
                        expr.span,
                        "spawn_subrun `child_cost_usd` must be a positive integer literal",
                    )
                })
            })
            .transpose()?;

        let active_ms = child_max_active_wall_ms
            .checked_add(dispatch_timeout_ms)
            .ok_or_else(|| error("E0701", span, "spawn_subrun active wall overflow"))?;

        let entry_pc = scope.pc;
        let completion = Trust::TaskOutput.meet(entry_pc).meet(inputs_val.trust);
        let mut field_values = BTreeMap::new();
        field_values.insert(
            "child_run_id".into(),
            Value::new(
                Type::scalar("Text"),
                Trust::VerifiedOp.meet(entry_pc),
                Json::Null,
            ),
        );
        field_values.insert(
            "status".into(),
            Value::new(
                Type::scalar("Text"),
                Trust::VerifiedOp.meet(entry_pc),
                Json::Null,
            ),
        );
        field_values.insert(
            "outputs_digest".into(),
            Value::new(Type::scalar("Digest"), completion, Json::Null),
        );
        field_values.insert(
            "output_summary".into(),
            Value::new(Type::scalar("Text"), completion, Json::Null),
        );
        let result = Value::record(field_values).reference(path);

        let mut args = BTreeMap::new();
        args.insert("target".to_owned(), workflow_val);
        args.insert("pin_digest".to_owned(), pin_val);
        args.insert("inputs".to_owned(), inputs_val);
        if let Some(ops) = authority_ops_val {
            args.insert("authority_ops".to_owned(), ops);
        }

        self.emit(
            path,
            "call",
            json!({
                "operation": "@std/control@1.spawn_subrun@1",
                "args": args,
                "timing": {
                    "timeout_ms": child_max_wall_ms,
                    "retries": 0,
                    "retry_backoff_ms": 0,
                    "cancel_grace_ms": 0,
                    "reconcile_timeout_ms": 0,
                },
                "subrun": {
                    "workflow": workflow_name,
                    "depth": depth,
                    "child_max_subrun_depth": child_max_subrun_depth,
                    "max_total_depth": max_total_depth,
                    "child_max_active_wall_ms": child_max_active_wall_ms,
                    "child_max_wall_ms": child_max_wall_ms,
                    "child_suspended_wall_ms": child_suspended_wall_ms,
                    "child_admission_wait_ms": child_admission_wait_ms,
                    "parent_slot_reacquire_wait_ms": parent_slot_reacquire_wait_ms,
                    "dispatch_timeout_ms": dispatch_timeout_ms,
                    "child_cost_usd": child_cost_usd,
                },
                "pc_entry": entry_pc,
                "completion": completion,
                "result_type": result.ty,
            }),
            span,
        )?;
        self.depend_on_completion(scope, completion, false);
        Ok((
            result,
            Bound {
                active_ms,
                wait_ms: 0,
                child_admission_wait_ms,
                child_suspended_ms: child_suspended_wall_ms,
                parent_slot_reacquire_wait_ms,
                agent_attempts: 0,
                steps: 0,
                max_subrun_depth: max_total_depth,
            },
        ))
    }

    fn notify_recipient(&mut self, scope: &mut Scope, expr: &'s Expression<'s>) -> Result<Value> {
        if let Ok(group) = self.owner_group(scope, expr) {
            if self
                .owners
                .is_some_and(|owners| !owners.contains_key(&group))
            {
                return Err(error(
                    "E0406",
                    expr.span,
                    "unknown pinned notification group",
                ));
            }
            return Ok(Value::new(
                Type::Group,
                Trust::PolicyLiteral,
                json!({"owner_group": group}),
            ));
        }
        let value = self.expected_expr(scope, expr, &Type::scalar("Principal"))?;
        if value.within.as_deref() != Some("policy.allowed_recipients") {
            return Err(error(
                "E0401",
                expr.span,
                "notification recipient must be within policy.allowed_recipients",
            ));
        }
        Ok(value)
    }

    pub(crate) fn agent_properties(&self, agent: &'s Agent<'s>) -> Result<Props<'s>> {
        let mut props = if let Some(from) = &agent.from {
            let template = self
                .templates
                .get(from.kind)
                .ok_or_else(|| error("E0201", from.span, "unknown agent template"))?;
            properties(&template.properties)?
        } else {
            Props::new()
        };
        let specific = properties(&agent.properties)?;
        only(&specific, AGENT_PROPS)?;
        if self.legacy_tools.is_none()
            && let Some(expr) = specific.get("tools")
        {
            if !self.tools_selected
                && !matches!(&expr.kind, ExpressionKind::List(items) if items.is_empty())
            {
                return Err(crate::tools::contract_required(expr.span));
            }
            return Err(error(
                "E0407",
                expr.span,
                "declare an agent ceiling with accepts, and choose tools at agent.run",
            ));
        }
        if let Some(expr) = specific.get("accepts") {
            if !self.tools_selected {
                return Err(crate::tools::contract_required(expr.span));
            }
            let ceiling = self.tool_ceiling(Some(expr), expr.span)?;
            if agent.from.is_some() {
                let inherited = self.tool_ceiling(props.get("accepts").copied(), expr.span)?;
                if ceiling.iter().any(|id| !inherited.contains(id)) {
                    return Err(error(
                        "E0407",
                        expr.span,
                        "agent accepts cannot widen the template ceiling",
                    ));
                }
            }
        }
        for key in ["agent", "context", "input"] {
            if let Some(expr) = specific.get(key) {
                return Err(error(
                    "E0201",
                    expr.span,
                    "run argument is not an agent declaration property",
                ));
            }
        }
        props.extend(specific);
        if props.contains_key("memory")
            && !self
                .tool_ceiling(props.get("accepts").copied(), agent.name.span)?
                .is_empty()
        {
            return Err(error(
                "E0407",
                agent.name.span,
                "agent memory requires an empty tool ceiling",
            ));
        }
        validate_timing(&props)?;
        if let Some(schema) = props.get("result_schema") {
            self.result_schema(schema)?;
        }
        let workspace_access = props
            .get("workspace_access")
            .map(|ws| parse_workspace_access(ws))
            .transpose()?;
        let read_only = props
            .get("read_only")
            .map(|expr| match expr.kind {
                ExpressionKind::Literal(Literal::Bool(value)) => Ok(value),
                _ => Err(error(
                    "E0201",
                    expr.span,
                    "read_only must be a Boolean literal",
                )),
            })
            .transpose()?
            .unwrap_or(false);
        if (read_only || workspace_access == Some("readonly"))
            && self
                .tool_ceiling(props.get("accepts").copied(), agent.name.span)?
                .iter()
                .any(|id| !crate::tools::allowed_at_site(id, true, Some("readonly")))
        {
            return Err(error(
                "E0407",
                agent.name.span,
                "read-only agents cannot accept writable tools",
            ));
        }
        if let Some(fs_expr) = props.get("filesystem_access") {
            let mode = parse_filesystem_access(fs_expr)?;
            if matches!(workspace_access, Some("readonly" | "readwrite")) && mode != "none" {
                return Err(error(
                    "E0201",
                    fs_expr.span,
                    "workspace_access cannot be combined with filesystem_access",
                ));
            }
            if read_only && mode == "read_write" {
                return Err(error(
                    "E0201",
                    fs_expr.span,
                    "read_only: true conflicts with filesystem_access: read_write",
                ));
            }
            if mode == "read_write" {
                return Err(error(
                    "E0901",
                    fs_expr.span,
                    "filesystem_access: read_write is deferred beyond Phase 1",
                ));
            }
        }
        Ok(props)
    }

    fn run(
        &mut self,
        scope: &mut Scope,
        path: &str,
        run: Props<'s>,
        span: Span,
    ) -> Result<(Value, Bound)> {
        only(&run, AGENT_PROPS)?;
        if let Some(expr) = run.get("accepts") {
            if !self.tools_selected {
                return Err(crate::tools::contract_required(expr.span));
            }
            return Err(error(
                "E0407",
                expr.span,
                "accepts belongs on the agent declaration",
            ));
        }
        let tools = if self.legacy_tools.is_some() {
            Vec::new()
        } else {
            self.tool_choices(path, run.get("tools").copied())?
        };
        let agent_name = required(&run, "agent", span, "E0201")?;
        let name = name_value(agent_name)?;
        let mut prefix = path.rsplit_once('/').map_or("", |(prefix, _)| prefix);
        let agent = loop {
            if let Some(agent) = self.agents.get(&(name, prefix.into())) {
                break *agent;
            }
            if prefix.is_empty() {
                return Err(error("E0201", agent_name.span, "unknown agent"));
            }
            prefix = prefix.rsplit_once('/').map_or("", |(prefix, _)| prefix);
        };
        let mut props = self.defaults.get(AGENT).cloned().unwrap_or_default();
        props.extend(self.agent_properties(agent)?);
        let accepts = self.tool_ceiling(props.get("accepts").copied(), span)?;
        if let Some(tool) = tools.iter().find(|tool| !accepts.contains(&tool.operation)) {
            return Err(error(
                "E0407",
                span,
                format!(
                    "agent tool `{}` is outside its accepts ceiling",
                    tool.operation
                ),
            ));
        }
        if self.legacy_tools.is_some() {
            self.capture_legacy_call(path, agent, &run);
        }
        props.extend(run);
        let schema = self.result_schema(required(&props, "result_schema", span, "E0201")?)?;
        let workspace_access = props
            .get("workspace_access")
            .map(|expr| parse_workspace_access(expr))
            .transpose()?;
        let explicit_read_only = props
            .get("read_only")
            .map(|expr| match expr.kind {
                ExpressionKind::Literal(Literal::Bool(value)) => Ok(value),
                _ => Err(error(
                    "E0201",
                    expr.span,
                    "read_only must be a Boolean literal",
                )),
            })
            .transpose()?;
        if workspace_access == Some("readonly") && explicit_read_only == Some(false) {
            return Err(error(
                "E0201",
                props["workspace_access"].span,
                "workspace_access: readonly conflicts with read_only: false (set read_only: true or omit read_only)",
            ));
        }
        if workspace_access == Some("readwrite") && explicit_read_only == Some(true) {
            return Err(error(
                "E0201",
                props["workspace_access"].span,
                "workspace_access: readwrite conflicts with read_only: true",
            ));
        }
        let read_only = match (explicit_read_only, workspace_access) {
            (Some(v), _) => v,
            (None, Some("readonly")) => true,
            (None, _) => false,
        };
        let mut agent_memories = Vec::new();
        let mut seen_memory_paths = std::collections::BTreeSet::new();
        let mut memory_trust = Trust::TaskOutput;
        if let Some(memory) = props.get("memory") {
            if !tools.is_empty() || !accepts.is_empty() {
                return Err(error(
                    "E0407",
                    memory.span,
                    "agent tools and memory are mutually exclusive",
                ));
            }
            if !read_only {
                return Err(error(
                    "E0407",
                    memory.span,
                    "writable agent memory bindings are not supported; set read_only: true",
                ));
            }
            for item in list(Some(*memory), memory.span, "E0407")? {
                let mem_name = name_value(item)?;
                let binding = scope
                    .memories
                    .get(mem_name)
                    .ok_or_else(|| error("E0407", item.span, "unknown agent memory reference"))?;
                if !seen_memory_paths.insert(binding.path.clone()) {
                    return Err(error("E0407", item.span, "duplicate agent memory"));
                }
                memory_trust = memory_trust
                    .meet(binding.min_trust)
                    .meet(binding.scope_trust);
                crate::memory::check_read_not_after_write_in_barrier(
                    scope,
                    &binding.identity,
                    item.span,
                )?;
                scope.memory_accesses.push(crate::memory::MemoryAccess {
                    memory: binding.identity.clone(),
                    kind: crate::memory::MemoryAccessKind::Read,
                    span: item.span,
                });
                let kind = match binding.kind {
                    crate::memory::MemoryKind::KeyValue { .. } => "key_value",
                    crate::memory::MemoryKind::EventLog { .. } => "event_log",
                };
                agent_memories.push(json!({
                    "path": binding.path,
                    "name": binding.identity.name,
                    "kind": kind,
                    "min_trust": binding.min_trust,
                    "read_only": read_only,
                }));
            }
        }
        for tool in &tools {
            let tool = &tool.operation;
            if !crate::tools::allowed_at_site(tool, read_only, workspace_access) {
                return Err(error(
                    "E0407",
                    span,
                    format!(
                        "agent tool `{tool}` is incompatible with this call's workspace access or read_only setting"
                    ),
                ));
            }
        }
        if scope.concurrent_depth != 0
            && tools
                .iter()
                .any(|tool| crate::tools::has_unknown_workspace_target(&tool.operation))
        {
            return Err(error(
                "E0407",
                span,
                "writable agent tools require a serialized call; overlapping targets cannot be ruled out",
            ));
        }
        let fs_access_expr = props.get("filesystem_access").copied();
        let fs_access = fs_access_expr
            .map(parse_filesystem_access)
            .transpose()?
            .unwrap_or("none");
        if read_only && fs_access == "read_write" {
            return Err(error(
                "E0201",
                fs_access_expr.map_or(span, |e| e.span),
                "read_only: true conflicts with filesystem_access: read_write",
            ));
        }
        let mut ctx_has_filesystem = false;
        let mut ctx_has_read_write = false;
        let mut args = BTreeMap::new();
        let provider_expr = required(&props, "provider", span, "E0201")?;
        args.insert(
            "provider",
            self.expected_expr(scope, provider_expr, &Type::scalar("Provider"))?,
        );
        if let Some(expr) = props.get("context") {
            let ctx_val = self.expected_expr(scope, expr, &Type::Context)?;
            ctx_has_filesystem = ctx_val.context_has_filesystem;
            ctx_has_read_write = ctx_val.context_has_read_write;
            args.insert("context", ctx_val);
        }
        if matches!(workspace_access, Some("readonly" | "readwrite"))
            && (fs_access != "none" || ctx_has_filesystem)
        {
            return Err(error(
                "E0201",
                fs_access_expr.map_or(span, |e| e.span),
                "workspace_access cannot be combined with filesystem_access or context.filesystem",
            ));
        }
        if (read_only || fs_access == "read_only") && ctx_has_read_write {
            return Err(error(
                "E0201",
                span,
                "read_only agent cannot mount a read_write context.filesystem entry",
            ));
        }
        if fs_access == "none" && ctx_has_filesystem {
            return Err(error(
                "E0407",
                span,
                "agent with filesystem_access: none cannot use a context with filesystem; set filesystem_access: read_only or remove context.filesystem",
            ));
        }
        if fs_access != "none" && !ctx_has_filesystem {
            return Err(error(
                "E0407",
                span,
                "agent with filesystem_access requires a context declaring filesystem",
            ));
        }
        if fs_access == "read_write" || ctx_has_read_write {
            return Err(error(
                "E0901",
                fs_access_expr.map_or(span, |e| e.span),
                "writable filesystem_access/entry is deferred beyond Phase 1",
            ));
        }
        for key in ["model", "role"] {
            if let Some(expr) = props.get(key) {
                args.insert(key, self.expected_expr(scope, expr, &Type::scalar("Text"))?);
            }
        }
        if let Some(expr) = props.get("input") {
            let value = self.expr(scope, expr)?;
            if !value.ty.bindable() {
                return Err(error(
                    "E0407",
                    expr.span,
                    "agent input cannot carry authority handles",
                ));
            }
            args.insert("input", value);
        }
        let placement = props
            .get("placement")
            .copied()
            .map(Self::placement_pool)
            .transpose()?;
        let timing = Timing::new(&props, span, false, true, false)?;
        let bound = timing.bound(span, true)?;
        let completion = args
            .values()
            .fold(memory_trust, |trust, arg| trust.meet(arg.trust));
        let mut operands = json!({
            "operation": "@std/agent@1.run@1", "harness": "afl-harness@1", "args": args,
            "timing": timing, "pc_entry": scope.pc, "completion": completion, "result_type": schema,
            "read_only": read_only, "accepts": accepts,
            "tools": tools.iter().map(crate::tools::ToolChoice::operand).collect::<Vec<_>>(),
        });
        if fs_access != "none" {
            let invocation_fs_effective = completion.meet(scope.pc);
            operands["filesystem_access"] = json!(fs_access);
            operands["filesystem_effective_trust"] = json!(invocation_fs_effective.as_str());
            operands["filesystem_output_trust"] =
                json!(invocation_fs_effective.meet(Trust::TaskOutput).as_str());
        }
        if !agent_memories.is_empty() {
            operands["memory"] = json!(agent_memories);
        }
        if let Some(ws) = workspace_access
            && ws != "none"
        {
            operands["workspace_access"] = json!(ws);
        }
        if let Some(pool) = placement {
            operands["placement"] = json!(format!("env.{pool}"));
        }
        self.emit(path, "call", operands, span)?;
        let result = Value::new(schema, completion.meet(scope.pc), Json::Null).reference(path);
        self.depend_on_completion(scope, completion, false);
        Ok((result, bound))
    }

    pub(crate) fn context(
        &mut self,
        scope: &mut Scope,
        path: &str,
        props: &'s [Property<'s>],
        span: Span,
    ) -> Result<Value> {
        let props = properties(props)?;
        only(
            &props,
            &[
                "include",
                "mounts",
                "filesystem",
                "max_tokens",
                "on_overflow",
            ],
        )?;
        let mut include = Vec::new();
        for expr in list(props.get("include").copied(), span, "E0201")? {
            let value = self.expr(scope, expr)?;
            if !value.ty.bindable() {
                return Err(error(
                    "E0407",
                    expr.span,
                    "context cannot include authority handles",
                ));
            }
            include.push(value);
        }
        let mounts = if let Some(expr) = props.get("mounts") {
            let ExpressionKind::Record(items) = &expr.kind else {
                return Err(error("E0201", expr.span, "mounts must be a record"));
            };
            let mounts = self.record(scope, items)?;
            for value in mounts.fields.values() {
                expect(value, &Type::scalar("ArtifactRef"), expr.span)?;
            }
            mounts
        } else {
            Value::record(BTreeMap::new())
        };
        let mut fs_trust = Trust::Top;
        let mut fs_has_filesystem = false;
        let mut fs_has_read_write = false;
        let filesystem_json = if let Some(fs_expr) = props.get("filesystem") {
            let ExpressionKind::Record(fs_items) = &fs_expr.kind else {
                return Err(error("E0201", fs_expr.span, "filesystem must be a record"));
            };
            let fs_props = properties(fs_items)?;
            only(&fs_props, &["cwd", "entries"])?;
            let entries_expr = required(&fs_props, "entries", fs_expr.span, "E0201")?;
            let ExpressionKind::Record(entry_items) = &entries_expr.kind else {
                return Err(error(
                    "E0201",
                    entries_expr.span,
                    "filesystem.entries must be a record",
                ));
            };
            if entry_items.is_empty() {
                return Err(error(
                    "E0201",
                    entries_expr.span,
                    "filesystem.entries must not be empty",
                ));
            }
            let mut entries_json = serde_json::Map::new();
            let mut folded_paths: Vec<(Vec<String>, String)> = Vec::new();
            let mut dir_mounts: BTreeSet<String> = BTreeSet::new();
            for item in entry_items {
                let raw_key = item.kind.name.kind;
                let key = if raw_key.starts_with('"') {
                    crate::compiler::decode(raw_key, item.kind.name.span)?
                } else {
                    raw_key.to_owned()
                };
                validate_nfc_relative_posix_path(&key, item.kind.name.span)?;
                let folded: Vec<String> = key.split('/').map(unicode_case_fold).collect();
                for (prev_folded, prev_key) in &folded_paths {
                    let overlap = (prev_folded.len() <= folded.len()
                        && folded[..prev_folded.len()] == prev_folded[..])
                        || (folded.len() <= prev_folded.len()
                            && prev_folded[..folded.len()] == folded[..]);
                    if overlap {
                        return Err(error(
                            "E0201",
                            item.kind.name.span,
                            format!(
                                "filesystem mount `{key}` collides or overlaps (case-folded) with `{prev_key}`"
                            ),
                        ));
                    }
                }
                folded_paths.push((folded, key.clone()));
                let ExpressionKind::Record(e_items) = &item.kind.value.kind else {
                    return Err(error(
                        "E0201",
                        item.kind.value.span,
                        "filesystem entry must be a record `{ source, access, paths? }`",
                    ));
                };
                let e_props = properties(e_items)?;
                only(&e_props, &["source", "access", "paths"])?;
                let src_expr = required(&e_props, "source", item.kind.value.span, "E0201")?;
                let src_val = self.expr(scope, src_expr)?;
                let mount_kind = match &src_val.ty {
                    Type::Scalar(s) if s == catalog::REPO_TREE => {
                        dir_mounts.insert(key.clone());
                        "repo_tree"
                    }
                    Type::Scalar(s) if s == catalog::DIR_REF => {
                        dir_mounts.insert(key.clone());
                        "dir_ref"
                    }
                    Type::Scalar(s) if s == "ArtifactRef" => "artifact_file",
                    _ => {
                        return Err(error(
                            "E0201",
                            src_expr.span,
                            "filesystem entry source must be @af/git@1.RepoTree, @std/fs@1.DirRef, or ArtifactRef",
                        ));
                    }
                };
                let access_expr = required(&e_props, "access", item.kind.value.span, "E0201")?;
                let access = match name_value(access_expr)? {
                    "read_only" => "read_only",
                    "read_write" => {
                        fs_has_read_write = true;
                        "read_write"
                    }
                    _ => {
                        return Err(error(
                            "E0201",
                            access_expr.span,
                            "filesystem entry access must be read_only or read_write",
                        ));
                    }
                };
                let paths_json = if let Some(paths_expr) = e_props.get("paths") {
                    if mount_kind == "repo_tree" {
                        return Err(error(
                            "E0201",
                            paths_expr.span,
                            "`paths` filter is not supported on @af/git@1.RepoTree in Phase 1",
                        ));
                    }
                    if mount_kind != "dir_ref" {
                        return Err(error(
                            "E0201",
                            paths_expr.span,
                            "`paths` filter is only valid on @std/fs@1.DirRef entries",
                        ));
                    }
                    let items = list(Some(*paths_expr), paths_expr.span, "E0201")?;
                    if items.is_empty() {
                        return Err(error(
                            "E0201",
                            paths_expr.span,
                            "filesystem entry `paths` filter must not be empty",
                        ));
                    }
                    let mut parsed_paths = Vec::with_capacity(items.len());
                    for p in items {
                        let text = string(p).ok_or_else(|| {
                            error(
                                "E0201",
                                p.span,
                                "filesystem entry `paths` items must be string literals",
                            )
                        })?;
                        validate_nfc_relative_posix_path(&text, p.span)?;
                        parsed_paths.push(text);
                    }
                    Some(parsed_paths)
                } else {
                    None
                };
                fs_trust = fs_trust.meet(src_val.trust);
                let mut entry_obj = json!({
                    "kind": mount_kind,
                    "source": src_val,
                    "access": access,
                    "source_trust": src_val.trust.as_str(),
                });
                if let Some(p) = paths_json {
                    entry_obj["paths"] = json!(p);
                }
                entries_json.insert(key, entry_obj);
            }
            let logical_cwd = if let Some(cwd_expr) = fs_props.get("cwd") {
                let cwd = string(cwd_expr).ok_or_else(|| {
                    error(
                        "E0201",
                        cwd_expr.span,
                        "filesystem.cwd must be a string literal",
                    )
                })?;
                validate_nfc_relative_posix_path(&cwd, cwd_expr.span)?;
                let in_dir_mount = dir_mounts.iter().any(|dir| {
                    cwd == *dir
                        || cwd
                            .strip_prefix(dir.as_str())
                            .is_some_and(|rest| rest.starts_with('/'))
                });
                if !in_dir_mount {
                    return Err(error(
                        "E0201",
                        cwd_expr.span,
                        format!(
                            "filesystem.cwd `{cwd}` must equal or lie within a mounted directory entry in exact NFC spelling"
                        ),
                    ));
                }
                cwd
            } else {
                ".".to_owned()
            };
            fs_has_filesystem = true;
            Some(json!({
                "cwd": logical_cwd,
                "entries": entries_json,
                "effective_trust": fs_trust.as_str(),
            }))
        } else {
            None
        };
        let max_tokens = required(&props, "max_tokens", span, "E0701")?;
        let max_tokens = integer(max_tokens).filter(|n| *n > 0).ok_or_else(|| {
            error(
                "E0701",
                max_tokens.span,
                "context requires finite max_tokens",
            )
        })?;
        let overflow = required(&props, "on_overflow", span, "E0201")?;
        let overflow_mode = name_value(overflow)?;
        if !matches!(overflow_mode, "fail" | "truncate_tail") {
            return Err(error(
                "E0201",
                overflow.span,
                "unsupported context overflow policy",
            ));
        }
        let trust = include
            .iter()
            .fold(mounts.trust.meet(fs_trust), |trust, value| {
                trust.meet(value.trust)
            });
        let effective_ctx_trust = trust.meet(scope.pc);
        let mut operands = json!({
            "include": include,
            "mounts": mounts,
            "max_tokens": max_tokens,
            "on_overflow": overflow_mode,
            "effective_trust": effective_ctx_trust.as_str(),
        });
        if let Some(mut fs) = filesystem_json {
            fs["effective_trust"] = json!(effective_ctx_trust.as_str());
            fs["output_trust"] = json!(effective_ctx_trust.meet(Trust::TaskOutput).as_str());
            operands["filesystem"] = fs;
        }
        self.emit(path, "context", operands, span)?;
        let mut val = Value::new(Type::Context, effective_ctx_trust, Json::Null).reference(path);
        val.context_has_filesystem = fs_has_filesystem;
        val.context_has_read_write = fs_has_read_write;
        Ok(val)
    }

    fn subflow(
        &mut self,
        scope: &mut Scope,
        path: &str,
        name: &'s str,
        props: &Props<'s>,
        span: Span,
    ) -> Result<(Value, Bound)> {
        let sub = self
            .subflows
            .get(name)
            .ok_or_else(|| error("E0201", span, format!("unknown subflow `{name}`")))?;
        if self.stack.contains(&name) || self.stack.len() >= 32 {
            return Err(error(
                "E0701",
                span,
                "recursive or excessively nested subflow",
            ));
        }
        let (params, result, limits, body) = (sub.params, sub.result, sub.limits, sub.body);
        let names = params
            .iter()
            .map(|field| field.kind.name.kind)
            .collect::<Vec<_>>();
        only(props, &names)?;
        let mut bindings = BTreeMap::new();
        let mut args = BTreeMap::new();
        for param in params {
            let field = &param.kind;
            let ty = self.resolve_type(&field.ty)?;
            if !ty.bindable() || field.within.is_some() {
                return Err(error(
                    "E0201",
                    param.span,
                    "unsupported subflow parameter type or refinement",
                ));
            }
            let expr = props
                .get(field.name.kind)
                .copied()
                .or(field.default.as_ref())
                .ok_or_else(|| {
                    error(
                        "E0201",
                        span,
                        format!("missing subflow argument `{}`", field.name.kind),
                    )
                })?;
            let value = self.expected_expr(scope, expr, &ty)?;
            check_range(&value, type_range(&field.ty)?, expr.span)?;
            if bindings
                .insert(
                    field.name.kind.into(),
                    value
                        .clone()
                        .reference(&format!("{path}/$args.{}", field.name.kind)),
                )
                .is_some()
            {
                return Err(error("E0102", param.span, "duplicate subflow parameter"));
            }
            args.insert(field.name.kind, value);
        }
        let mut nested = Scope {
            pc: scope.pc,
            loop_depth: scope.loop_depth,
            restrict_decisions: scope.restrict_decisions,
            optional_arm: scope.optional_arm,
            deferred_outbox: scope.deferred_outbox,
            concurrent_depth: scope.concurrent_depth,
            ..Scope::default()
        };
        nested.values = bindings;
        if let Some(policy) = scope.values.get("policy") {
            nested.values.insert("policy".into(), policy.clone());
        }
        let expected = self.resolve_type(result)?;
        self.stack.push(name);
        self.emit(path, "subflow", json!({"name": name, "args": args}), span)?;
        let compiled = self.block_with_result(&mut nested, path, body, Some(&expected));
        self.stack.pop();
        let (result_value, bound, _) = compiled?;
        let value =
            result_value.ok_or_else(|| error("E0301", body.span, "subflow must emit a result"))?;
        expect(&value, &expected, body.span)?;
        check_range(&value, type_range(result)?, body.span)?;
        if !expected.bindable() {
            return Err(error(
                "E0502",
                body.span,
                "subflow cannot export a decision receipt",
            ));
        }
        let limits = limits
            .map(|header| match &header.kind {
                HeaderKind::Limits(props) => properties(props).map(|props| (props, header.span)),
                _ => unreachable!("parser only accepts a limits block"),
            })
            .transpose()?;
        let local_bound = self.charge_hooks(bound, path, None)?;
        let pause_bound = self.check_limits(
            &format!("{path}/$limits"),
            &nested,
            limits.as_ref().map(|(props, span)| (props, *span)),
            local_bound,
            body.span,
        )?;
        if scope.deferred_outbox {
            crate::memory::check_read_after_write_in_barrier(
                &scope.memory_accesses,
                &nested.memory_accesses,
            )?;
        }
        scope.memory_accesses.extend(nested.memory_accesses);
        scope.hook_accesses.extend(nested.hook_accesses);
        if nested.dependent_continuation {
            scope.depend_on(nested.pc);
        }
        Ok((value.reference(path), bound.add(pause_bound, span)?))
    }
    pub(crate) fn result_schema(&self, expr: &Expression<'_>) -> Result<Type> {
        if let ExpressionKind::Name(name) = &expr.kind {
            if let Some(schema) = self.schemas.get(name.kind) {
                return Ok(schema.clone());
            }
            return Err(self.unknown_schema_error(name.kind, expr.span));
        }
        if let Some(id) = string(expr) {
            if let Some(schema) = catalog::schema(&id) {
                return Ok(schema);
            }
            if let Some(local_name) = id.strip_prefix("@local/").or(Some(id.as_str()))
                && let Some(schema) = self.schemas.get(local_name)
            {
                return Ok(schema.clone());
            }
            return Err(self.unknown_schema_error(&id, expr.span));
        }
        Err(error(
            "E0201",
            expr.span,
            "result_schema must identify a declared local schema or a bundled versioned record",
        ))
    }

    fn unknown_schema_error(&self, requested: &str, span: Span) -> crate::Error {
        let local_hint = if self.schemas.is_empty() {
            String::new()
        } else {
            let names: Vec<&str> = self.schemas.keys().map(String::as_str).collect();
            format!("; declared local schemas: {}", names.join(", "))
        };
        error(
            "E0201",
            span,
            format!(
                "unknown result_schema `{requested}` (expected a declared local schema or bundled record such as `@std/agent@1/ReviewReport`, `@std/agent@1/EvalVerdict`{local_hint})"
            ),
        )
    }
}

fn parse_workspace_access(expr: &Expression<'_>) -> Result<&'static str> {
    let raw: Option<String> = match &expr.kind {
        ExpressionKind::Name(name) => Some(name.kind.to_owned()),
        _ => string(expr),
    };
    match raw.as_deref() {
        Some("none") => Ok("none"),
        Some("readonly") => Ok("readonly"),
        Some("readwrite") => Ok("readwrite"),
        _ => Err(error(
            "E0201",
            expr.span,
            "workspace_access must be `none`, `readonly`, or `readwrite`",
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use ed25519_dalek::{Signer, SigningKey};

    use crate::{
        compile_resolved,
        trust::{KeyQuorum, TrustAnchor, VerifiedTrust},
    };

    fn signed_trust(bench_attestations: &str) -> VerifiedTrust {
        let root_key = SigningKey::from_bytes(&[7u8; 32]);
        let admin_key = SigningKey::from_bytes(&[9u8; 32]);
        let encode_pub = |key: &SigningKey| {
            let mut hex = String::with_capacity(64);
            for byte in key.verifying_key().as_bytes() {
                use std::fmt::Write;
                let _ = write!(&mut hex, "{byte:02x}");
            }
            format!("ed25519:{hex}")
        };
        let root_pub = encode_pub(&root_key);
        let admin_pub = encode_pub(&admin_key);
        let body = format!(
            r#"schema = "afl-trust/1"
serial = 1
expires_at = "2099-01-01T00:00:00Z"

[packages."@af/bench@1"]
max_output_trust = "VerifiedOp"
allowed_ops = ["run_suite", "run_patch", "evaluate_delta"]
allowed_effect_classes = ["sandbox_exec"]
allowed_attestations = [{bench_attestations}]

[packages."@std/agent@1"]
max_output_trust = "TaskOutput"
allowed_ops = ["run"]
allowed_effect_classes = ["sandbox_exec"]
allowed_attestations = []

[packages."@std/notify@1"]
max_output_trust = "VerifiedOp"
allowed_ops = ["send"]
allowed_effect_classes = ["idempotent_notify"]
allowed_attestations = []

[principals."principal:owner"]
pubkey = "{root_pub}"

[owners]
research_owners = ["principal:owner"]

[workflows.bench_measurement_trust]
repositories = ["acme/repo"]
allowed_ops = ["@af/bench@1.run_suite@1", "@af/bench@1.run_patch@1", "@std/agent@1.run@1", "@std/notify@1.send@1"]
allow_self_approval = false
quorum_group = "research_owners"
minimum_quorum = 1
required_groups = []
protected_paths = []
"#
        );
        let preimage = VerifiedTrust::signing_bytes(&body).unwrap();
        let sign = |signer: &str, key: &SigningKey| {
            let mut entry = toml::Table::new();
            entry.insert("signer".into(), toml::Value::String(signer.into()));
            entry.insert(
                "signature".into(),
                toml::Value::String(format!(
                    "ed25519:{}",
                    URL_SAFE_NO_PAD.encode(key.sign(&preimage).to_bytes())
                )),
            );
            toml::Value::Table(entry)
        };
        let mut table: toml::Table = toml::from_str(&body).unwrap();
        table.insert(
            "root_signatures".into(),
            toml::Value::Array(vec![sign("root", &root_key)]),
        );
        table.insert(
            "policy_admin_signatures".into(),
            toml::Value::Array(vec![sign("admin", &admin_key)]),
        );
        let signed = toml::to_string(&table).unwrap();
        let anchor = TrustAnchor {
            minimum_serial: 1,
            roots: KeyQuorum {
                threshold: 1,
                keys: BTreeMap::from([("root".into(), root_pub)]),
            },
            policy_admins: KeyQuorum {
                threshold: 1,
                keys: BTreeMap::from([("admin".into(), admin_pub)]),
            },
        };
        VerifiedTrust::verify(&signed, &anchor, &BTreeSet::new(), 1_700_000_000_000).unwrap()
    }

    #[test]
    fn run_patch_attested_fields_require_signed_measurement_attestation() {
        let source = r#"afl 1
import "@af/bench@1" as bench
import "@af/git@1" as git

workflow bench_measurement_trust {
  inputs {
    repo_ref: git.RepoSlug within policy.allowed_repos
    metric: Identifier within policy.allowed_metrics
    candidate_patch: ArtifactRef
  }
  policy {
    branch: git.Branch
  }
  limits {
    max_active_wall: 1h
    max_wall: 2h
    max_cost_usd: 10
  }
  step baseline = call bench.run_suite@1(
    repo_ref: in.repo_ref
    branch: policy.branch
    metric: in.metric
    timeout: 5m
  )
  step trial = call bench.run_patch@1(
    repo_ref: baseline.verified_repo
    origin_base_sha: baseline.resolved_commit
    base_ref: baseline.resolved_commit
    patch_ref: in.candidate_patch
    metric: baseline.verified_metric
    expected_worker_fingerprint: baseline.worker_fingerprint
    timeout: 5m
  )
  outputs {
    score: trial.score
    harness: trial.harness_integrity_digest
    patch_sha: trial.patch_sha
  }
}
"#;
        let output_trust = |compiled: &crate::Compilation, name: &str| {
            compiled
                .ir
                .outputs
                .iter()
                .find(|entry| entry["name"] == name)
                .expect("output entry")["value"]["trust"]
                .as_str()
                .expect("trust string")
                .to_owned()
        };

        // Without "measurement" in allowed_attestations, trial measurement fields
        // must NOT gain VerifiedOp trust; they retain ordinary input-derived trust.
        let without_measurement = signed_trust(r#""observation""#);
        let compiled_without = compile_resolved(
            "bench.afl",
            source,
            Some(without_measurement.owners()),
            &BTreeMap::new(),
            Some(&without_measurement),
        )
        .unwrap_or_else(|err| panic!("unexpected compile error: {err:#?}"));
        assert_eq!(output_trust(&compiled_without, "score"), "Untrusted");
        assert_eq!(output_trust(&compiled_without, "harness"), "Untrusted");
        assert_eq!(output_trust(&compiled_without, "patch_sha"), "Untrusted");

        // With "measurement" in allowed_attestations, attested measurement fields
        // gain VerifiedOp trust while candidate-derived patch_sha remains Untrusted.
        let with_measurement = signed_trust(r#""observation", "measurement""#);
        let compiled_with = compile_resolved(
            "bench.afl",
            source,
            Some(with_measurement.owners()),
            &BTreeMap::new(),
            Some(&with_measurement),
        )
        .unwrap_or_else(|err| {
            panic!("expected compilation with measurement attestation: {err:#?}")
        });
        assert_eq!(output_trust(&compiled_with, "score"), "VerifiedOp");
        assert_eq!(output_trust(&compiled_with, "harness"), "VerifiedOp");
        assert_eq!(output_trust(&compiled_with, "patch_sha"), "Untrusted");
    }
}
