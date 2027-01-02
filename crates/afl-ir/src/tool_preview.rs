//! Historic source comparison. The legacy lowering stays private to this module.

use std::collections::BTreeMap;

use afl_lang::ast::{Agent, Expression, ExpressionKind, Literal, Postfix, Property};
use serde_json::{Value, json};

use crate::{
    Diagnostics, Location,
    catalog::AGENT,
    compiler::{self, Compiler, Props},
    parse_error, source_diagnostics, source_digest,
};

impl<'s> Compiler<'s> {
    pub(crate) fn capture_legacy_call(
        &mut self,
        path: &str,
        agent: &'s Agent<'s>,
        run: &Props<'s>,
    ) {
        let template = agent.from.as_ref().map(|name| self.templates[name.kind]);
        let direct_tools = |props: &'s [Property<'s>]| {
            props
                .iter()
                .find(|entry| entry.kind.name.kind == "tools")
                .map(|entry| &entry.kind.value)
        };
        let declared = run
            .get("tools")
            .copied()
            .map(|expr| (expr, "call"))
            .or_else(|| direct_tools(&agent.properties).map(|expr| (expr, "agent")))
            .or_else(|| {
                template
                    .and_then(|agent| direct_tools(&agent.properties))
                    .map(|expr| (expr, "template"))
            })
            .or_else(|| {
                self.defaults
                    .get(AGENT)
                    .and_then(|props| props.get("tools"))
                    .copied()
                    .map(|expr| (expr, "defaults"))
            });
        let mut operations = Vec::new();
        let mut checks = Vec::new();
        let mut unresolved_tool_spans = Vec::new();
        if let Some((expr, origin)) = declared {
            match &expr.kind {
                ExpressionKind::List(entries) => {
                    for entry in entries {
                        let span = Location::new(self.file, self.source, entry.span);
                        let Some(operation) = operation_name(entry) else {
                            unresolved_tool_spans.push(span);
                            continue;
                        };
                        let canonical = if operation.starts_with('@') {
                            Some(operation.clone())
                        } else {
                            operation.split_once('.').and_then(|(alias, name)| {
                                let package = self.imports.get(alias)?;
                                let (name, version) = name.split_once('@').unwrap_or((name, "1"));
                                Some(format!("{package}.{name}@{version}"))
                            })
                        }
                        .filter(|id| crate::tools::is_locked_agent_tool(id));
                        if canonical.as_deref() == Some("@std/exec@1.run@1") {
                            checks.push(operation.clone());
                        }
                        operations.push(json!({
                            "operation": operation, "current_identity": canonical, "origin": origin,
                            "source_span": span,
                        }));
                    }
                }
                _ => unresolved_tool_spans.push(Location::new(self.file, self.source, expr.span)),
            }
        }
        self.legacy_tools
            .as_mut()
            .expect("legacy preview mode")
            .insert(
                path.into(),
                json!({
                    "agent": agent.name.kind,
                    "template": template.map(|template| json!({
                        "name": template.name.kind,
                        "source_span": Location::new(self.file, self.source, template.name.span),
                    })),
                    "tools_origin": declared.map(|(_, origin)| origin),
                    "call_tools_present": run.contains_key("tools"),
                    "operations": operations,
                    "checks": checks,
                    "unresolved_tool_spans": unresolved_tool_spans,
                }),
            );
    }
}

fn operation_name(expr: &Expression<'_>) -> Option<String> {
    match &expr.kind {
        ExpressionKind::Literal(Literal::String(_)) => crate::compiler::string(expr)
            .filter(|name| !name.is_empty() && name.contains('.'))
            .filter(|name| {
                name.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-@/".contains(&b))
            }),
        ExpressionKind::Name(name) => Some(name.kind.into()),
        ExpressionKind::Operation(op) => {
            let mut name = compiler::path_text(&op.path);
            if let Some(version) = &op.version {
                name.push('@');
                name.push_str(version.kind);
            }
            Some(name)
        }
        ExpressionKind::Postfix { base, suffixes } => {
            let ExpressionKind::Name(base) = &base.kind else {
                return None;
            };
            let mut name = base.kind.to_owned();
            for suffix in suffixes {
                let Postfix::Member(member) = &suffix.kind else {
                    return None;
                };
                name.push('.');
                name.push_str(member.kind);
            }
            Some(name)
        }
        _ => None,
    }
}

/// Compare legacy declarations as source evidence. No legacy IR can leave this function.
pub fn legacy_tool_preview(file: &str, source: &str) -> std::result::Result<Value, Diagnostics> {
    let digest = source_digest(source);
    let result = afl_lang::parse_legacy_tool_preview(source)
        .map_err(parse_error)
        .and_then(|program| {
            compiler::compile_inner(
                &program,
                file,
                source,
                &digest,
                None,
                &BTreeMap::new(),
                compiler::Mode::LegacyPreview,
            )
        });
    let (compiled, preview) =
        result.map_err(|error| source_diagnostics(file, source, digest.clone(), error))?;
    let mut calls = preview.expect("legacy lowering collects preview evidence");
    for op in &compiled.ir.opcodes {
        let Some(call) = calls.get_mut(&op.path) else {
            continue;
        };
        let args = &op.operands["args"];
        let context = args["context"]["expression"]["ref"]
            .as_str()
            .and_then(|path| {
                compiled
                    .ir
                    .opcodes
                    .iter()
                    .find(|op| op.path == path && op.op == "context")
            });
        call["source_span"] = json!(compiled.source_map.spans[&op.path]);
        call["provider"] = args["provider"]["expression"]["ref"].clone();
        call["workspace_access"] = op.operands["workspace_access"].clone();
        call["workspace_scope"] = match op.operands["workspace_access"].as_str() {
            Some("readonly" | "readwrite") => json!("admitted_workspace"),
            _ => Value::Null,
        };
        call["filesystem_access"] = op.operands["filesystem_access"].clone();
        call["read_only"] = op.operands["read_only"].clone();
        call["memory"] = op.operands["memory"].clone();
        call["mounts"] = context.map_or(Value::Null, |ctx| {
            json!({
                "artifacts": ctx.operands["mounts"]["expression"]["record"].as_object()
                    .map(|fields| fields.keys().collect::<Vec<_>>()).unwrap_or_default(),
                "filesystem": ctx.operands["filesystem"]["entries"].as_object()
                    .map(|entries| entries.iter().map(|(path, spec)| json!({
                        "path": path, "access": spec["access"], "paths": spec["paths"],
                    })).collect::<Vec<_>>()).unwrap_or_default(),
            })
        });
        call["native_powers"] = json!("unverified");
    }
    Ok(json!({"source_digest": digest, "workflow": compiled.ir.workflow_id, "calls": calls}))
}
