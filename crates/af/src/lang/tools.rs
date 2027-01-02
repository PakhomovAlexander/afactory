//! Read-only operator views of the compiler's locked tool authority.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

use afl_engine::pool::{
    ANTIGRAVITY_BACKEND, CLAUDE_SUBSCRIPTION_BACKEND, CODEX_SUBSCRIPTION_BACKEND,
};
use afl_ir::{
    AGENT_TOOL_CONTRACT, Compilation, locked_agent_tools,
    package::{self, LoadError, LockMode},
};
use clap::{Args, Subcommand};
use serde_json::{Value, json};

use super::{
    compiled, config,
    lifecycle::implementer::{self, BindingReadiness},
};

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// List built-in agent operations locked to this compiler's tool contract
    List {
        /// Select the locked catalog
        #[arg(long, required = true)]
        locked: bool,
        /// Print the locked catalog as JSON
        #[arg(long)]
        json: bool,
    },
    /// Look up an exact operation in the locked catalog
    Inspect {
        /// Exact operation ID or versioned built-in shorthand
        operation: String,
        /// Print the matching catalog entry or unknown status as JSON
        #[arg(long)]
        json: bool,
    },
    /// Show the effective choices in a locked workflow without starting a run
    Plan(Plan),
}

#[derive(Debug, Args)]
pub(crate) struct Plan {
    /// AFL source or a portable .ir.json compilation next to its afl.lock
    file: PathBuf,
    /// Offline environment metadata
    #[arg(long)]
    env: Option<PathBuf>,
    /// Compare against a legacy AFL source file without producing a legacy run
    #[arg(long, value_name = "LEGACY.afl")]
    migration_preview: Option<PathBuf>,
    /// Print the offline tool plan as JSON
    #[arg(long)]
    json: bool,
}

pub(super) fn run(command: &Command) -> i32 {
    match command {
        Command::List { json: machine, .. } => catalog(None, *machine),
        Command::Inspect { operation, json } => catalog(Some(operation), *json),
        Command::Plan(args) => plan(args),
    }
}

fn catalog(selector: Option<&str>, machine: bool) -> i32 {
    let operations: Vec<_> = locked_agent_tools()
        .filter(|entry| {
            selector.is_none_or(|selector| {
                let id = operation(entry);
                id == selector
                    || id
                        .strip_prefix("@af/")
                        .or_else(|| id.strip_prefix("@std/"))
                        .and_then(|name| name.split_once('@'))
                        .and_then(|(package, rest)| {
                            rest.split_once('.').map(|(_, tail)| (package, tail))
                        })
                        .is_some_and(|(package, tail)| selector == format!("{package}.{tail}"))
            })
        })
        .collect();
    let unknown = selector.is_some() && operations.is_empty();
    if machine {
        print_json(&json!({
            "schema": "afl/tools-catalog@1",
            "tool_contract": AGENT_TOOL_CONTRACT,
            "status": if unknown { "unknown" } else { "locked" },
            "operations": operations,
        }));
    } else if unknown {
        println!("Unknown operation in the {AGENT_TOOL_CONTRACT} catalog");
    } else {
        println!("Locked agent tools ({AGENT_TOOL_CONTRACT})");
        for item in operations {
            println!("  {} ({})", operation(&item), text(&item["access"]));
            if selector.is_some() {
                println!("    Binding schema {}", item["binding_schema"]);
                if !item["bundled_signature"].is_null() {
                    println!("    Bundled signature {}", item["bundled_signature"]);
                }
            }
        }
    }
    i32::from(unknown)
}

fn read_file(path: &Path, max: usize) -> std::io::Result<String> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::fcntl::OFlag::O_NONBLOCK.bits())
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("expected a regular file"));
    }
    let mut contents = String::new();
    file.take(max as u64 + 1).read_to_string(&mut contents)?;
    if contents.len() > max {
        return Err(std::io::Error::other("input exceeds the size limit"));
    }
    Ok(contents)
}

fn verified_plan(path: &Path) -> Result<(Compilation, String), LoadError> {
    let label = path.to_string_lossy();
    if label.ends_with(".ir.json") {
        let bytes = read_file(path, compiled::MAX_BYTES).map_err(LoadError::Source)?;
        let (artifact, loaded) = compiled::load_transport(&bytes).map_err(|error| match error {
            compiled::TransportError::Invalid(message) => LoadError::Package(message),
            compiled::TransportError::Package(error) => error,
        })?;
        loaded.require_adjacent_lock(path)?;
        let compiled = loaded
            .compile(artifact.source_map.file().unwrap_or(&label), None)
            .map_err(LoadError::Diagnostics)?;
        artifact
            .check_lowering(&compiled)
            .map_err(|message| LoadError::Package(message.into()))?;
        return Ok((compiled, loaded.closure_digest().into()));
    }
    if path.extension().is_none_or(|ext| ext != "afl") {
        return Err(LoadError::Package(
            "expected an .afl or .ir.json file".into(),
        ));
    }
    let loaded = package::load(path, LockMode::Require)?;
    let compiled = loaded
        .compile(&label, None)
        .map_err(LoadError::Diagnostics)?;
    Ok((compiled, loaded.closure_digest().into()))
}

fn plan(args: &Plan) -> i32 {
    const VERB: &str = "tools plan";
    let (compiled, lock_digest) = match verified_plan(&args.file) {
        Ok(result) => result,
        Err(error) => return super::load_error(VERB, &args.file, args.json, error),
    };
    let env = args
        .env
        .as_deref()
        .map(|path| {
            let text =
                read_file(path, 8 * 1024 * 1024).map_err(|_| "cannot read environment file")?;
            // Environment decoder errors can contain source lines with credential material.
            config::parse_environment(&text).map_err(|_| "invalid offline environment")
        })
        .transpose();
    let env = match env {
        Ok(env) => env,
        Err(error) => return super::fail(VERB, &args.file, args.json, error, 3),
    };
    let mut document = describe_plan(&compiled, &lock_digest, env.as_ref());
    if let Some(path) = &args.migration_preview {
        let source = match read_file(path, 8 * 1024 * 1024) {
            Ok(source) => source,
            Err(error) => return super::fail(VERB, path, args.json, &error.to_string(), 1),
        };
        let legacy = match afl_ir::legacy_tool_preview(&path.to_string_lossy(), &source) {
            Ok(legacy) => legacy,
            Err(diagnostics) => return super::emit_diagnostics(&diagnostics, args.json),
        };
        document["migration_preview"] = compare(legacy, &document);
    }
    if args.json {
        print_json(&document);
    } else {
        print_plan(&document);
    }
    0
}

fn describe_plan(
    compiled: &Compilation,
    lock_digest: &str,
    env: Option<&config::Environment>,
) -> Value {
    let catalog: Vec<_> = locked_agent_tools().collect();
    let contexts: BTreeMap<_, _> = compiled
        .ir
        .opcodes
        .iter()
        .filter(|op| op.op == "context")
        .map(|op| (op.path.as_str(), &op.operands))
        .collect();
    let calls: Vec<_> = compiled.ir.opcodes.iter().filter(|op| {
        op.op == "call" && op.operands["operation"] == "@std/agent@1.run@1"
    }).map(|call| {
        let operands = &call.operands;
        let alias = operands["args"]["provider"]["expression"]["ref"].as_str()
            .and_then(|r| r.strip_prefix("env."));
        let provider = alias.and_then(|name| env?.provider(name));
        let choices = operands["tools"].as_array().expect("compiled tool list");
        let context = operands["args"]["context"]["expression"]["ref"].as_str()
            .and_then(|path| contexts.get(path).copied());
        let route = route(operands, choices, provider, context);
        let tools: Vec<_> = choices.iter().map(|tool| {
            let id = operation(tool);
            let entry = catalog.iter().find(|entry| operation(entry) == id)
                .expect("compiled tools belong to the catalog");
            json!({
                "operation": id,
                "version": entry["version"],
                "binding_schema": entry["binding_schema"],
                "scope": if let Some((_, path)) = afl_ir::workspace_tool(tool) {
                    json!({"kind": "exact_workspace_path", "path": path})
                } else {
                    match id {
                        "@af/git@1.apply_patch@1" => json!({"kind": "host_admitted_patch"}),
                        "@std/exec@1.run@1" => json!({"kind": "host_admitted_task_check"}),
                        _ => json!({"kind": "binding_has_no_target"}),
                    }
                },
                "route": route,
            })
        }).collect();
        json!({
            "site": call.path,
            "source_span": compiled.source_map.spans[&call.path],
            "provider_alias": alias,
            "workspace_access": operands["workspace_access"],
            "filesystem_access": operands["filesystem_access"],
            "read_only": operands["read_only"],
            "ceiling": operands["accepts"],
            "tools": tools,
            "budget": {
                "timeout_ms": operands["timing"]["timeout_ms"],
                "retries": operands["timing"]["retries"],
                "configured_attempt_cost_usd": provider.map(|p| p.max_attempt_cost_usd.get_ref()),
                "cost_enforcement": provider.map(|p| match p.budget_enforcement {
                    config::BudgetEnforcement::Hard => "hard",
                    config::BudgetEnforcement::SoftPerAttempt => "soft_per_attempt",
                }),
            },
        })
    }).collect();
    let limits = compiled
        .ir
        .opcodes
        .iter()
        .find(|op| op.path == "$limits" && op.op == "limits");
    json!({
        "schema": "afl/tools-plan@3",
        "workflow": compiled.ir.workflow_id,
        "tool_contract": compiled.ir.tool_contract,
        "lock_digest": lock_digest,
        "ir_digest": compiled.ir.ir_digest,
        "budget": limits.map(|op| {
            let cost = &op.operands["max_cost_usd"];
            let has_cost_expression = !op.operands["max_cost_usd_expr"].is_null();
            json!({
                "max_wall_ms": op.operands["max_wall_ms"],
                "max_active_wall_ms": op.operands["max_active_wall_ms"],
                "max_cost_usd": (!has_cost_expression).then_some(cost),
                "max_cost_usd_static_upper_bound": has_cost_expression.then_some(cost),
                "agent_attempts": op.operands["bound"]["agent_attempts"],
            })
        }),
        "calls": calls,
    })
}

fn route(
    operands: &Value,
    tools: &[Value],
    provider: Option<&config::Provider>,
    context: Option<&Value>,
) -> Value {
    let args = &operands["args"];
    let (kind, readiness, reason): (&str, &str, std::borrow::Cow<'static, str>) =
        match provider.map(|p| (p.backend.as_str(), p.model.as_str())) {
            None => ("unknown", "unknown", "no offline provider binding".into()),
            Some((
                ANTIGRAVITY_BACKEND | CODEX_SUBSCRIPTION_BACKEND | CLAUDE_SUBSCRIPTION_BACKEND,
                _,
            )) if operands.get("placement").is_some() => (
                "none",
                "unavailable",
                "this backend does not support remote pool placement".into(),
            ),
            Some((
                ANTIGRAVITY_BACKEND | CODEX_SUBSCRIPTION_BACKEND | CLAUDE_SUBSCRIPTION_BACKEND,
                model,
            )) if implementer::selects_tools(tools)
                && operands["read_only"] == false
                && operands.get("memory").is_none()
                && operands["filesystem_access"].is_null()
                && implementer::patch_result(&operands["result_type"]) =>
            {
                match implementer::offline_bindings(args, context, model) {
                    BindingReadiness::Compatible => (
                        "host_implementer",
                        "unapproved",
                        "requires an admitted implementer, exact source and check scope".into(),
                    ),
                    BindingReadiness::Incompatible => (
                        "none",
                        "unavailable",
                        implementer::diagnose_static_input(args, context)
                            .map(std::borrow::Cow::Owned)
                            .unwrap_or_else(|| {
                                std::borrow::Cow::Borrowed(
                                    "this call does not satisfy the implementer context and input requirements",
                                )
                            }),
                    ),
                    BindingReadiness::Unresolved => (
                        "unknown",
                        "unknown",
                        "implementer context or input requires runtime values".into(),
                    ),
                }
            }
            Some((ANTIGRAVITY_BACKEND | CODEX_SUBSCRIPTION_BACKEND, expected_model))
                if tools
                    .iter()
                    .all(|binding| afl_ir::workspace_tool(binding).is_some())
                    && operands["workspace_access"] == "readonly"
                    && operands["read_only"] == true
                    && args.get("context").is_some() =>
            {
                let model = args
                    .get("model")
                    .map(|value| value["expression"]["literal"].as_str());
                match model {
                    Some(Some(model)) if model != expected_model => (
                        "none",
                        "unavailable",
                        "call model differs from the offline provider model".into(),
                    ),
                    Some(None) => (
                        "unknown",
                        "unknown",
                        "call model requires runtime values".into(),
                    ),
                    None | Some(Some(_)) => (
                        "native_mediated",
                        "unapproved",
                        "requires admitted provider, workspace and run authority".into(),
                    ),
                }
            }
            Some((
                ANTIGRAVITY_BACKEND | CODEX_SUBSCRIPTION_BACKEND | CLAUDE_SUBSCRIPTION_BACKEND,
                _,
            )) => (
                "none",
                "unavailable",
                "this backend has no route for the selected call scope and tool set".into(),
            ),
            Some(_) => (
                "unknown",
                "unknown",
                "no matching offline route evidence".into(),
            ),
        };
    json!({
        "kind": kind,
        "readiness": readiness,
        "reason": reason,
        "approval_timing": if readiness == "unavailable" { "none" } else { "before_dispatch" },
        "executable": false,
    })
}

fn compare(legacy: Value, plan: &Value) -> Value {
    let old = legacy["calls"].as_object().expect("legacy calls object");
    let calls = plan["calls"].as_array().expect("plan calls array");
    let same_workflow = legacy["workflow"] == plan["workflow"];
    let planned: BTreeMap<_, _> = calls
        .iter()
        .map(|call| (text(&call["site"]), call))
        .collect();
    let sites: BTreeSet<_> = old
        .keys()
        .map(String::as_str)
        .chain(planned.keys().copied())
        .collect();
    let comparison: Vec<_> = sites.into_iter().map(|site| {
        let proposed = planned.get(site).copied().filter(|_| same_workflow);
        let previous = old.get(site);
        let mut unresolved = vec!["live equivalence and consumer feedback are unverified"];
        if !same_workflow || previous.is_none() || proposed.is_none() {
            unresolved.push("no matching call in the other workflow");
        }
        if previous.is_some_and(|call| {
            !call["unresolved_tool_spans"].as_array().expect("unresolved tool spans array").is_empty()
        }) {
            unresolved.push("legacy tool selection is incomplete due to unresolved expressions");
        }
        let mut excluded_operations = Vec::new();
        if let (Some(previous), Some(proposed)) = (previous, proposed) {
            if previous["workspace_access"] != proposed["workspace_access"] {
                unresolved.push("workspace access changed");
            }
            if previous["filesystem_access"] != proposed["filesystem_access"] {
                unresolved.push("filesystem access changed");
            }
            if let Some(operations) = previous["operations"].as_array() {
                let choices = proposed["tools"].as_array().expect("compiled tools array");
                excluded_operations = operations.iter().filter(|op| {
                    !op["current_identity"].as_str().is_some_and(|id| {
                        choices.iter().any(|choice| operation(choice) == id)
                    })
                }).map(operation).collect();
                if operations.iter().any(|op| op["current_identity"].is_null()) {
                    unresolved.push("legacy operations include identities outside the current locked catalog");
                }
            }
        }
        json!({
            "site": site,
            "legacy": previous,
            "proposed_ceiling": proposed.map(|call| &call["ceiling"]),
            "explicit_bindings": proposed.map(|call| &call["tools"]),
            "excluded_operations": excluded_operations,
            "excluded_effects": ["implicit_shell", "implicit_provider_tools", "implicit_workspace_targets", "implicit_mounts"],
            "unresolved_differences": unresolved,
        })
    }).collect();
    json!({
        "legacy_source_digest": legacy["source_digest"],
        "legacy_workflow": legacy["workflow"],
        "comparison_basis": "source_only",
        "calls": comparison,
    })
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or("unknown")
}

fn operation(value: &Value) -> &str {
    value.as_str().unwrap_or_else(|| text(&value["operation"]))
}

fn print_json(document: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(document).expect("tool report serializes")
    );
}

fn print_plan(document: &Value) {
    println!("Offline tool plan for {}", text(&document["workflow"]));
    println!(
        "  Contract {} · lock {}",
        document["tool_contract"]
            .as_str()
            .unwrap_or("none selected"),
        text(&document["lock_digest"])
    );
    println!("  Workflow budget {}", document["budget"]);
    if let Some(bound) = document["budget"]["max_cost_usd_static_upper_bound"].as_u64() {
        println!(
            "    Cost ceiling depends on authenticated inputs. Static upper bound {bound} USD. Effective ceiling unresolved."
        );
    }
    for call in document["calls"].as_array().expect("plan calls array") {
        let tools = call["tools"].as_array().expect("call tools array");
        println!(
            "  {} ({}) · {} effective operations",
            text(&call["site"]),
            text(&call["provider_alias"]),
            tools.len()
        );
        println!(
            "    Ceiling {} · budget {}",
            call["ceiling"], call["budget"]
        );
        for tool in tools {
            println!(
                "    {} · {} · {} ({})",
                operation(tool),
                tool["scope"],
                text(&tool["route"]["readiness"]),
                text(&tool["route"]["reason"])
            );
            println!(
                "      Binding schema {} · approval {}",
                tool["binding_schema"],
                text(&tool["route"]["approval_timing"])
            );
        }
    }
    if let Some(preview) = document.get("migration_preview") {
        println!(
            "Legacy source comparison for {}",
            text(&preview["legacy_workflow"])
        );
        for site in preview["calls"].as_array().expect("comparison calls array") {
            println!("  {}", text(&site["site"]));
            println!("    Legacy {}", site["legacy"]);
            println!(
                "    Excluded {} · legacy operations {}",
                site["excluded_effects"], site["excluded_operations"]
            );
            for difference in site["unresolved_differences"]
                .as_array()
                .expect("differences array")
            {
                println!("    {}", text(difference));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migration_comparison_matches_scalar_and_object_operation_ids() {
        let legacy = json!({
            "workflow": "plan",
            "calls": {"draft": {"unresolved_tool_spans": [], "operations": [
                {"operation": "git.apply_patch", "current_identity": "@af/git@1.apply_patch@1"},
                {"operation": "workspace.read_file", "current_identity": "@af/workspace@1.read_file@1"},
                {"operation": "exec.run", "current_identity": "@std/exec@1.run@1"},
                {"operation": "external.lookup", "current_identity": null}
            ]}}
        });
        let proposed = json!({
            "workflow": "plan",
            "calls": [{"site": "draft", "tools": [
                "@af/git@1.apply_patch@1",
                {"operation": "@af/workspace@1.read_file@1", "path": "README.md"}
            ]}]
        });
        assert_eq!(
            compare(legacy, &proposed)["calls"][0]["excluded_operations"],
            json!(["exec.run", "external.lookup"])
        );
    }
}
