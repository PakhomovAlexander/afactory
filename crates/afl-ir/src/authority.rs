use std::collections::{BTreeMap, BTreeSet};

use afl_lang::{Span, ast::*};
use serde_json::{Value as Json, json};

use crate::compiler::{Compiler, Props, duration, only, path_text, required, string};
use crate::model::{Bound, Scope};
use crate::{Result, SourceFix, Trust, Type, Value, error};

pub const INSPECT_CANDIDATE: &str = "@af/git@1.inspect_candidate@1";
const CANDIDATE_SUBJECT: &[&str] = &["repo", "base_sha", "head_sha", "diff_ref", "diff_digest"];

/// Check the subject echoed by the trusted connector and require attributed contributors.
pub fn candidate_observation_matches(arguments: &Json, observation: &Json) -> bool {
    CANDIDATE_SUBJECT.iter().all(|key| {
        arguments
            .get(key)
            .is_some_and(|expected| observation.get(key) == Some(expected))
    }) && observation["contributors"]
        .as_array()
        .is_some_and(|contributors| !contributors.is_empty())
}

/// Principal identities from an authenticated owner directory, keyed by group.
/// Repeated identities in a group never increase its voting capacity.
pub type OwnerGroups = BTreeMap<String, BTreeSet<String>>;

#[derive(Clone)]
pub(crate) struct Decision {
    authorized: BTreeSet<String>,
    bind: Vec<Json>,
    bind_span: Option<Span>,
    pub depth: usize,
    exclusion_observations: BTreeSet<String>,
    consumer: Option<Json>,
}

pub(crate) struct DecisionRequest<'s> {
    pub props: Props<'s>,
    pub approval: Option<(&'s Expression<'s>, Props<'s>)>,
    pub span: Span,
}

impl<'s> Compiler<'s> {
    pub(crate) fn decide(
        &mut self,
        scope: &mut Scope,
        path: &str,
        request: DecisionRequest<'s>,
        consumer_args: Option<&BTreeMap<String, Value>>,
    ) -> Result<(Value, Bound)> {
        let DecisionRequest {
            props,
            approval,
            span,
        } = request;
        if scope.pure || scope.restrict_decisions {
            return Err(error("E0701", span, "decisions are forbidden here"));
        }
        let (
            choices,
            authorized,
            quorum,
            group,
            exclusions,
            expires,
            bind,
            requires,
            all_of,
            prompt,
            payload,
        ) = if let Some((group_expr, props)) = approval {
            only(&props, &["quorum", "exclude", "expires"])?;
            let quorum = required(&props, "quorum", span, "E0503")?;
            let quorum = crate::compiler::integer(quorum)
                .filter(|n| *n > 0)
                .ok_or_else(|| error("E0503", quorum.span, "quorum must be a positive integer"))?;
            let group = self.owner_group(scope, group_expr)?;
            let (exclusions, covered) =
                self.exclusions(scope, props.get("exclude").copied(), span)?;
            let expires = duration(required(&props, "expires", span, "E0702")?)?;
            let bind = consumer_args
                .expect("approval consumer args")
                .values()
                .map(|value| binding(value, span))
                .collect::<Result<Vec<_>>>()?;
            (
                vec!["approve".to_owned(), "reject".to_owned()],
                BTreeSet::from(["approve".to_owned()]),
                quorum,
                group,
                (exclusions, covered),
                expires,
                bind,
                Vec::new(),
                Vec::new(),
                None,
                None,
            )
        } else {
            only(
                &props,
                &[
                    "choice",
                    "authorized_choices",
                    "quorum",
                    "require",
                    "exclude",
                    "expires",
                    "bind",
                    "prompt",
                    "payload_digest",
                ],
            )?;
            let choice_expr = required(&props, "choice", span, "E0506")?;
            let choices = choice_list(choice_expr)?;
            let authorized = match props.get("authorized_choices") {
                Some(expr) => choice_list(expr)?.into_iter().collect::<BTreeSet<_>>(),
                None => {
                    let mut diagnostic = error(
                        "E0506",
                        choice_expr.span,
                        "decision requires explicit authorized_choices",
                    );
                    if choices.len() == 1 {
                        let end = choice_expr.span.end;
                        diagnostic.edit = Some(Box::new(SourceFix {
                            span: Span { start: end, end },
                            description: "Specify the single offered choice as authorized".into(),
                            applicability: "maybe_incorrect",
                            replacement: format!(
                                ", authorized_choices: {}",
                                &self.source[choice_expr.span.start..end]
                            ),
                        }));
                    }
                    return Err(diagnostic);
                }
            };
            if authorized.iter().any(|choice| !choices.contains(choice)) {
                return Err(error(
                    "E0506",
                    span,
                    "authorized choices must be offered choices",
                ));
            }
            let q = required(&props, "quorum", span, "E0503")?;
            let (quorum, group) = self.quorum(scope, q)?;
            let expires = duration(required(&props, "expires", span, "E0702")?)?;
            let (exclusions, covered) =
                self.exclusions(scope, props.get("exclude").copied(), span)?;
            let mut require_groups = Vec::new();
            let mut all_of_groups = Vec::new();
            for item in list(props.get("require").copied(), span, "E0507")? {
                if let ExpressionKind::AllOf(group) = &item.kind {
                    all_of_groups.push(self.named_owner_group(
                        scope,
                        &path_text(group),
                        group.span,
                    )?);
                } else {
                    require_groups.push(self.owner_group(scope, item)?);
                }
            }
            let bind = list(props.get("bind").copied(), span, "E0506")?
                .iter()
                .map(|expr| {
                    let value = self.expr(scope, expr)?;
                    if !value.ty.bindable() {
                        return Err(error(
                            "E0506",
                            expr.span,
                            "decision cannot bind an authority handle",
                        ));
                    }
                    binding(&value, expr.span)
                })
                .collect::<Result<Vec<_>>>()?;
            let prompt = props
                .get("prompt")
                .map(|expr| self.expected_expr(scope, expr, &Type::scalar("Text")))
                .transpose()?;
            let payload = props
                .get("payload_digest")
                .map(|expr| self.expected_expr(scope, expr, &Type::scalar("Digest")))
                .transpose()?;
            (
                choices,
                authorized,
                quorum,
                group,
                (exclusions, covered),
                expires,
                bind,
                require_groups,
                all_of_groups,
                prompt,
                payload,
            )
        };
        let (exclusions, exclusion_observations) = exclusions;
        if let Some(owners) = self.owners {
            verify_quorum(owners, &group, quorum, &requires, &all_of, span)?;
        }
        let mut canonical_bind = bind;
        canonical_bind.sort_by_cached_key(Json::to_string);
        self.emit(path, "decide", json!({
            "choice": choices, "authorized_choices": authorized, "authority": {
                "quorum": {"group": group, "k": quorum}, "require_groups": requires, "all_of_groups": all_of,
                "exclude": exclusions, "allow_self_approval": false
            },
            "expires_ms": expires, "bind": canonical_bind, "prompt": prompt, "payload_digest": payload,
        }), span)?;
        self.decisions.insert(
            path.into(),
            Decision {
                authorized,
                bind: canonical_bind,
                bind_span: props.get("bind").map(|expr| expr.span),
                depth: scope.loop_depth,
                exclusion_observations,
                consumer: None,
            },
        );
        let mut receipt = Value::new(Type::Receipt, Trust::HumanSigned, json!({"ref": path}));
        receipt.receipt = Some(path.into());
        // Deciding can expire before the enclosing block continues.
        scope.depend_on(scope.pc);
        Ok((
            receipt,
            Bound {
                wait_ms: expires,
                ..Bound::default()
            },
        ))
    }

    pub(crate) fn consume(
        &mut self,
        scope: &mut Scope,
        receipt: &Value,
        op_id: &str,
        args: &BTreeMap<String, Value>,
        needs_exclusion: bool,
        span: Span,
    ) -> Result<()> {
        let path = receipt
            .receipt
            .as_ref()
            .filter(|_| receipt.ty == Type::Receipt)
            .ok_or_else(|| error("E0506", span, "endorse_with requires a decision receipt"))?;
        let decision = self
            .decisions
            .get_mut(path)
            .ok_or_else(|| error("E0506", span, "unknown decision receipt"))?;
        if decision.depth != scope.loop_depth {
            return Err(error(
                "E0502",
                span,
                "a receipt cannot be captured by a different loop iteration",
            ));
        }
        if scope.spent.contains(path) {
            return Err(error(
                "E0501",
                span,
                "decision receipt may already have been consumed",
            ));
        }
        if !scope
            .choices
            .get(path)
            .is_some_and(|choice| decision.authorized.contains(choice))
        {
            return Err(error(
                "E0506",
                span,
                "every path to this consumer must prove an authorized receipt choice",
            ));
        }
        let named = args
            .iter()
            .map(|(name, value)| Ok((name, binding(value, span)?)))
            .collect::<Result<BTreeMap<_, _>>>()?;
        let mut actual = named.values().cloned().collect::<Vec<_>>();
        actual.sort_by_cached_key(Json::to_string);
        if !covers(&decision.bind, &actual) {
            // Offer a byte edit only for a single missing reference. Compare the
            // entire typed binding multiset before proposing to widen the decision.
            if let Some(bind_span) = decision.bind_span
                && actual.len() == decision.bind.len() + 1
                && let Some((index, reference)) =
                    actual.iter().enumerate().find_map(|(index, item)| {
                        let reference = item["expression"]["ref"].as_str()?;
                        actual[..index]
                            .iter()
                            .chain(&actual[index + 1..])
                            .eq(&decision.bind)
                            .then_some((index, reference))
                    })
            {
                let end = bind_span.end;
                let before_close = self.source[bind_span.start..end - 1].trim_end();
                let separator = if decision.bind.is_empty() || before_close.ends_with(',') {
                    ""
                } else {
                    ", "
                };
                let operation = op_id.rsplit_once('.').map_or(op_id, |(_, op)| op);
                let package = op_id.split_once('.').map_or("", |(package, _)| package);
                let package = package.rsplit('/').next().unwrap_or(package);
                let alias = package.split('@').next().unwrap_or(package);
                let display_op = format!("{alias}.{operation}");
                let mut diagnostic = error(
                    "E0506",
                    bind_span,
                    format!(
                        "Decision `{path}` omits consumer argument `{reference}` passed to `{display_op}` from `bind`"
                    ),
                );
                // The sorted binding can contain duplicates, so only emit a
                // machine-applicable edit for a newly bound reference.
                if reference.starts_with("in.")
                    && !decision.bind.contains(&actual[index])
                    && !before_close.contains("//")
                {
                    diagnostic.edit = Some(Box::new(SourceFix {
                        span: Span {
                            start: end - 1,
                            end,
                        },
                        description: format!("Append `{reference}` to `{path}.bind` list"),
                        applicability: "machine_applicable",
                        replacement: format!("{separator}{reference}]"),
                    }));
                }
                return Err(diagnostic);
            }
            return Err(error(
                "E0506",
                span,
                "decision bind does not exactly match the typed consumer business arguments",
            ));
        }
        if needs_exclusion {
            let locator = args.get("repo").map(|value| &value.expression);
            let selector = if op_id.contains(".merge@") {
                args.get("pr_number")
            } else {
                args.get("issue_number")
            };
            let expected_observer = if op_id.contains(".merge@") {
                "@af/git@1.fetch_pr@1"
            } else {
                "@af/github@2.fetch_issue@2"
            };
            let covered = if op_id == "@af/git@1.open_pr@1" && selector.is_none() {
                self.opcodes.iter().any(|op| {
                    op.op == "call"
                        && op.operands["operation"] == INSPECT_CANDIDATE
                        && decision.exclusion_observations.contains(&op.path)
                        && CANDIDATE_SUBJECT.iter().all(|&key| {
                            args.get(key).is_some_and(|value| {
                                op.operands["args"][key]["expression"] == value.expression
                            })
                        })
                })
            } else {
                self.opcodes.iter().any(|op| {
                    op.op == "call"
                        && op.operands["operation"] == expected_observer
                        && decision.exclusion_observations.contains(&op.path)
                        && locator.is_some_and(|locator| {
                            op.operands["args"]["repo"]["expression"] == *locator
                        })
                        && selector.is_some_and(|selector| {
                            op.operands["args"][if op_id.contains(".merge@") {
                                "pr_number"
                            } else {
                                "issue_number"
                            }]["expression"]
                                == selector.expression
                        })
                        && (!op_id.contains(".merge@")
                            || args.get("head_sha").is_some_and(|head| {
                                op.operands["args"]["head_sha"]["expression"] == head.expression
                            }))
                })
            };
            if !covered {
                return Err(error(
                    "E0503",
                    span,
                    "decision exclusions must identify verified affected principals for this consumer target",
                ));
            }
        }
        let consumer = json!({"op_id": op_id, "args": named});
        if decision
            .consumer
            .as_ref()
            .is_some_and(|prior| prior != &consumer)
        {
            return Err(error(
                "E0506",
                span,
                "a decision cannot bind different consumers on different paths",
            ));
        }
        decision.consumer = Some(consumer.clone());
        let opcode = self
            .opcodes
            .iter_mut()
            .find(|op| op.path == *path)
            .expect("decision already emitted");
        opcode.operands["consumer_binding"] = consumer;
        scope.spent.insert(path.clone());
        Ok(())
    }

    fn exclusions(
        &mut self,
        scope: &mut Scope,
        expr: Option<&'s Expression<'s>>,
        span: Span,
    ) -> Result<(Vec<Value>, BTreeSet<String>)> {
        let mut values = vec![Value::new(
            Type::scalar("Principal"),
            Trust::VerifiedOp,
            json!({"ref": "run.started_by"}),
        )];
        let mut observations = BTreeSet::new();
        let mut authors = BTreeSet::new();
        let mut editors = BTreeSet::new();
        for item in list(expr, span, "E0507")? {
            let value = self.expr(scope, item)?;
            let principal = Type::scalar("Principal");
            let email = Type::scalar(crate::catalog::EMAIL);
            let field = value.expression["ref"]
                .as_str()
                .and_then(|path| path.rsplit_once('.'));
            // Selection of a candidate can depend on Task output. Only the signed,
            // subject-checked connector may attribute the selected candidate, and
            // consume() still requires that exact subject for issue-free opening.
            let candidate_observation = field.is_some_and(|(path, field)| {
                field == "contributors"
                    && self
                        .trust
                        .is_none_or(crate::trust::VerifiedTrust::allows_candidate_attribution)
                    && self.opcodes.iter().any(|op| {
                        op.path == path
                            && op.op == "call"
                            && op.operands["operation"] == INSPECT_CANDIDATE
                    })
            });
            if !(value.ty == principal || value.ty == Type::list(principal) || value.ty == email)
                || !(value.trust.satisfies(Trust::VerifiedOp) || candidate_observation)
            {
                return Err(error(
                    "E0507",
                    item.span,
                    "exclude must contain verified principals, principal lists, or payee emails",
                ));
            }
            if let Some((path, field)) = field {
                match field {
                    "contributors" => {
                        observations.insert(path.into());
                    }
                    "author" => {
                        authors.insert(path.to_owned());
                    }
                    "editors" => {
                        editors.insert(path.to_owned());
                    }
                    _ => {}
                }
            }
            // Keep index 0 strictly as the compiler's implicit `run.started_by`
            // sentinel so an explicit author `exclude: [run.started_by]` lands
            // at index >= 1 and is never conflated with the implicit default.
            if !values[1..]
                .iter()
                .any(|prior| prior.expression == value.expression)
            {
                values.push(value);
            }
        }
        observations.extend(authors.intersection(&editors).cloned());
        Ok((values, observations))
    }

    pub(crate) fn owner_group(&self, scope: &Scope, expr: &Expression<'_>) -> Result<String> {
        let ExpressionKind::Postfix { base, suffixes } = &expr.kind else {
            return Err(error(
                "E0406",
                expr.span,
                "expected a pinned owner-group reference",
            ));
        };
        if let (ExpressionKind::Name(root), [suffix]) = (&base.kind, suffixes.as_slice())
            && let Postfix::Member(member) = &suffix.kind
        {
            return self.named_owner_group(
                scope,
                &format!("{}.{}", root.kind, member.kind),
                expr.span,
            );
        }
        Err(error(
            "E0406",
            expr.span,
            "expected a pinned owner-group reference",
        ))
    }

    pub(crate) fn quorum(&self, scope: &Scope, quorum: &Expression<'_>) -> Result<(u64, String)> {
        let ExpressionKind::Quorum { count, group } = &quorum.kind else {
            return Err(error(
                "E0406",
                quorum.span,
                "quorum must identify a pinned owner group",
            ));
        };
        let quorum = count
            .kind
            .parse::<u64>()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| error("E0503", count.span, "quorum must be positive and finite"))?;
        let group = self.named_owner_group(scope, &path_text(group), group.span)?;
        Ok((quorum, group))
    }

    pub(crate) fn named_owner_group(
        &self,
        scope: &Scope,
        name: &str,
        span: Span,
    ) -> Result<String> {
        let group = name
            .strip_prefix("policy.")
            .filter(|group| !group.contains('.'))
            .ok_or_else(|| {
                error(
                    "E0406",
                    span,
                    "expected a symbolic policy owner-group reference",
                )
            })?;
        if scope
            .values
            .get("policy")
            .is_some_and(|policy| policy.fields.contains_key(group))
            || matches!(
                group,
                "allowed_repos"
                    | "trusted_issue_authors"
                    | "allowed_recipients"
                    | "etl_sources"
                    | "allowed_metrics"
                    | "org_ns"
            )
        {
            return Err(error(
                "E0406",
                span,
                "policy values cannot supply signing authority",
            ));
        }
        Ok(group.into())
    }
}

pub(crate) fn list<'a, 's>(
    expr: Option<&'a Expression<'s>>,
    span: Span,
    code: &'static str,
) -> Result<&'a [Expression<'s>]> {
    match expr.map(|expr| &expr.kind) {
        Some(ExpressionKind::List(items)) => Ok(items),
        None => Ok(&[]),
        _ => Err(error(
            code,
            expr.map_or(span, |expr| expr.span),
            "expected an explicit list",
        )),
    }
}

fn choice_list(expr: &Expression<'_>) -> Result<Vec<String>> {
    let mut choices = Vec::new();
    for item in list(Some(expr), expr.span, "E0506")? {
        let choice = string(item)
            .filter(|choice| !choice.is_empty() && !choices.contains(choice))
            .ok_or_else(|| {
                error(
                    "E0506",
                    item.span,
                    "choices must be distinct, nonempty text literals",
                )
            })?;
        choices.push(choice);
    }
    if choices.is_empty() {
        return Err(error("E0506", expr.span, "choices must not be empty"));
    }
    Ok(choices)
}

fn binding(value: &Value, span: Span) -> Result<Json> {
    if !value.ty.bindable() {
        return Err(error(
            "E0506",
            span,
            "decision cannot bind an authority handle",
        ));
    }
    Ok(json!({"type": value.ty, "expression": value.expression}))
}

/// Match each consumer binding with one decision binding. A union argument that the consumer takes
/// as a concrete type is still signed in that type, and is covered by its typed source.
fn covers(bind: &[Json], actual: &[Json]) -> bool {
    let mut open = bind.to_vec();
    let mut take = |binding: &Json| {
        open.iter()
            .position(|candidate| candidate == binding)
            .map(|index| open.swap_remove(index))
            .is_some()
    };
    let rest: Vec<_> = actual.iter().filter(|binding| !take(binding)).collect();
    rest.into_iter().all(|binding| {
        let coerce = &binding["expression"]["coerce"];
        contains_union(&coerce["from"])
            && !contains_union(&coerce["type"])
            && take(&json!({"type": coerce["from"], "expression": coerce["expression"]}))
    }) && open.is_empty()
}

fn contains_union(ty: &Json) -> bool {
    match ty {
        Json::Object(fields) => ty["kind"] == "union" || fields.values().any(contains_union),
        Json::Array(items) => items.iter().any(contains_union),
        _ => false,
    }
}

pub(crate) fn verify_quorum(
    owners: &OwnerGroups,
    group: &str,
    quorum: u64,
    requires: &[String],
    all_of: &[String],
    span: Span,
) -> Result<()> {
    if owners
        .values()
        .flatten()
        .any(|principal| principal.is_empty() || principal.to_lowercase() != *principal)
    {
        return Err(error(
            "E0406",
            span,
            "owner directory must use canonical lowercase principal identities",
        ));
    }
    let members = |name: &str| {
        owners.get(name).ok_or_else(|| {
            error(
                "E0406",
                span,
                format!("unknown pinned owner group `{name}`"),
            )
        })
    };
    let mut reserved = BTreeSet::new();
    for group in all_of {
        let group = members(group)?;
        if group.is_empty()
            || group
                .iter()
                .any(|principal| !reserved.insert(principal.clone()))
        {
            return Err(error(
                "E0503",
                span,
                "all-of groups cannot be satisfied by distinct principals",
            ));
        }
    }
    let voters = members(group)?;
    if quorum > voters.len() as u64 {
        return Err(error(
            "E0503",
            span,
            "quorum exceeds distinct principal count",
        ));
    }
    let mut slots = vec![voters; quorum as usize];
    for group in requires {
        slots.push(members(group)?);
    }
    if !distinct_signers(&slots, &reserved) {
        return Err(error(
            "E0503",
            span,
            "quorum and required groups cannot be satisfied by distinct principals",
        ));
    }
    Ok(())
}

/// Match one distinct principal per authority slot, excluding already reserved principals.
pub fn distinct_signers(slots: &[&BTreeSet<String>], reserved: &BTreeSet<String>) -> bool {
    let mut matches = BTreeMap::new();
    for slot in 0..slots.len() {
        // Search for an augmenting path without recursion on caller-provided group sizes.
        let mut queue = std::collections::VecDeque::from([slot]);
        let mut seen = BTreeMap::new();
        let mut solution = None;
        while let Some(current) = queue.pop_front() {
            for principal in slots[current] {
                if reserved.contains(principal) || seen.contains_key(principal) {
                    continue;
                }
                seen.insert(principal, current);
                if let Some(prior) = matches.get(principal).copied() {
                    queue.push_back(prior);
                } else {
                    solution = Some(principal);
                    break;
                }
            }
            if solution.is_some() {
                break;
            }
        }
        let Some(mut principal) = solution else {
            return false;
        };
        loop {
            let current = seen[principal];
            let prior = matches
                .iter()
                .find_map(|(key, value)| (*value == current).then_some(*key));
            matches.insert(principal, current);
            let Some(previous) = prior else { break };
            principal = previous;
        }
    }
    true
}

#[cfg(test)]
#[test]
fn a_decision_covers_the_union_source_of_a_converted_argument() {
    let text = json!({"kind": "scalar", "value": "Text"});
    let union =
        json!({"kind": "union", "value": [{"kind": "scalar", "value": "Identifier"}, text]});
    let list = |ty: &Json| json!({"kind": "list", "value": ty});
    let source = |ty: &Json, name: &str| json!({"type": ty, "expression": {"ref": name}});
    let converted = |to: &Json, from: &Json, name: &str| {
        json!({"type": to, "expression": {"coerce": {
            "type": to, "from": from, "expression": {"ref": name}
        }}})
    };
    let (topic, summary) = (source(&union, "in.topic"), source(&union, "in.summary"));
    let actual = [
        converted(&text, &union, "in.topic"),
        converted(&text, &union, "in.summary"),
    ];
    assert!(covers(&actual, &actual));
    assert!(covers(&[topic.clone(), summary.clone()], &actual));
    assert!(covers(&[topic.clone(), actual[1].clone()], &actual));
    assert!(covers(
        &[source(&list(&union), "in.topics")],
        &[converted(&list(&text), &list(&union), "in.topics")]
    ));
    // Every argument needs its own binding, and nothing else may be bound.
    assert!(!covers(&[topic.clone(), topic.clone()], &actual));
    assert!(!covers(std::slice::from_ref(&topic), &actual));
    assert!(!covers(&[topic, summary.clone(), summary], &actual));
}
