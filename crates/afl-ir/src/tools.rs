use std::collections::{BTreeMap, BTreeSet};

use afl_lang::{Span, ast::*};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use crate::{
    Result,
    authority::list,
    compiler::{Compiler, string},
    error,
};

pub const CONTRACT: &str = "afl.tools/1";

const MAX_WORKSPACE_PATH_BYTES: usize = 4096;
// Rust's trim uses Unicode White_Space. List those characters explicitly so the schema
// does not depend on the validator's interpretation of \s or Unicode property escapes.
const EDGE_WHITESPACE: &str =
    r"[\u0009-\u000d\u0020\u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]";

pub(crate) fn contract_required(span: Span) -> crate::Error {
    error(
        "tools.contract_required",
        span,
        "add tool_contract \"afl.tools/1\" immediately after afl 1 to use agent tool authority",
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Pure,
    WorkspaceRead,
    Write,
}

const OPERATIONS: &[(&str, Access)] = &[
    ("@af/git@1.apply_patch@1", Access::Write),
    ("@af/media@1.generate_art@1", Access::Write),
    ("@af/podcast@1.script_outline@1", Access::Pure),
    ("@af/workspace@1.list_files@1", Access::WorkspaceRead),
    ("@af/workspace@1.read_file@1", Access::WorkspaceRead),
    ("@af/workspace@1.search@1", Access::WorkspaceRead),
    ("@std/exec@1.run@1", Access::Write),
];

fn operation_access(id: &str) -> Option<Access> {
    OPERATIONS
        .iter()
        .find_map(|(name, access)| (*name == id).then_some(*access))
}

pub(crate) fn is_locked_agent_tool(id: &str) -> bool {
    operation_access(id).is_some()
}

/// Exact operation signatures recognized by the selected agent tool contract.
pub fn locked_agent_tools() -> impl Iterator<Item = Json> {
    OPERATIONS.iter().map(|(id, access)| {
        let signature = crate::bundled_operation(id);
        let version = id.rsplit_once('@').expect("versioned tool").1;
        serde_json::json!({
            "operation": id,
            "version": version,
            "binding_schema": if *access == Access::WorkspaceRead {
                serde_json::json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["operation", "path"],
                    "properties": {
                        "operation": {"const": id},
                        "path": {
                            "type": "string",
                            "minLength": 1,
                            "maxLength": MAX_WORKSPACE_PATH_BYTES,
                            "x-maxUtf8Bytes": MAX_WORKSPACE_PATH_BYTES,
                            "description": "Canonical workspace-relative path. Also enforce x-maxUtf8Bytes on the UTF-8 encoding.",
                            "pattern": r"^[^/]+(?:/[^/]+)*$",
                            "not": {"pattern": format!(
                                r"(?:^|/)\.{{1,2}}(?:/|$)|[\\:\u0000-\u001f\u007f-\u009f]|^{EDGE_WHITESPACE}|{EDGE_WHITESPACE}$"
                            )}
                        }
                    }
                })
            } else {
                serde_json::json!({"const": id})
            },
            "bundled_signature": signature.map(|signature| serde_json::json!({
                "arguments": signature.args,
                "optional": signature.optional,
                "result": signature.fields,
            })),
            "access": match access {
                Access::Pure => "pure",
                Access::WorkspaceRead => "workspace_read",
                Access::Write => "write",
            },
        })
    })
}

pub(crate) fn has_unknown_workspace_target(id: &str) -> bool {
    matches!(id, "@af/git@1.apply_patch@1" | "@std/exec@1.run@1")
}

pub(crate) fn allowed_at_site(id: &str, read_only: bool, workspace_access: Option<&str>) -> bool {
    match operation_access(id) {
        Some(Access::Pure) => true,
        Some(Access::WorkspaceRead) => read_only && workspace_access == Some("readonly"),
        Some(Access::Write) => !read_only && workspace_access != Some("readonly"),
        None => false,
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceBinding<'a> {
    operation: &'a str,
    path: &'a str,
}

fn restricted_path(path: &str) -> bool {
    path.len() <= MAX_WORKSPACE_PATH_BYTES
        && path.trim() == path
        && !path.contains(['\\', ':'])
        && !path.chars().any(char::is_control)
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

/// Decode a mediated workspace tool and its required workspace-relative target.
pub fn workspace_tool(value: &Json) -> Option<(&str, &str)> {
    let binding = WorkspaceBinding::deserialize(value).ok()?;
    (operation_access(binding.operation) == Some(Access::WorkspaceRead)
        && restricted_path(binding.path))
    .then_some((binding.operation, binding.path))
}

pub(crate) fn validate_ir_call(value: &Json, contract: Option<&str>) -> bool {
    let ids = |key, bindings: bool| {
        let entries = value.get(key)?.as_array()?;
        let mut ids = BTreeSet::new();
        for entry in entries {
            let id = if bindings && entry.is_object() {
                workspace_tool(entry).map(|(id, _)| id)?
            } else {
                let id = entry.as_str()?;
                if bindings && operation_access(id) == Some(Access::WorkspaceRead) {
                    return None;
                }
                id
            };
            if operation_access(id).is_none() || !ids.insert(id) {
                return None;
            }
        }
        Some(ids)
    };
    let (Some(accepts), Some(tools), Some(read_only)) = (
        ids("accepts", false),
        ids("tools", true),
        value["read_only"].as_bool(),
    ) else {
        return false;
    };
    let workspace = value["workspace_access"].as_str();
    (contract == Some(CONTRACT) || accepts.is_empty() && tools.is_empty())
        && tools.is_subset(&accepts)
        && tools
            .iter()
            .all(|id| allowed_at_site(id, read_only, workspace))
        && (accepts.is_empty() || value.get("memory").is_none())
}

#[derive(Clone)]
pub(crate) enum ToolName {
    Binding(ToolChoice),
    List(Vec<ToolChoice>),
}

#[derive(Clone)]
pub(crate) struct ToolChoice {
    pub(crate) operation: String,
    path: Option<String>,
}

impl ToolChoice {
    pub(crate) fn operand(&self) -> Json {
        match &self.path {
            Some(path) => serde_json::json!(WorkspaceBinding {
                operation: &self.operation,
                path,
            }),
            None => Json::from(self.operation.as_str()),
        }
    }
}

impl<'s> Compiler<'s> {
    fn bind_tool(&self, operation: String, path: Option<String>, span: Span) -> Result<ToolChoice> {
        // The locked workspace operations have no default for their required path binding.
        if path.is_none() && operation_access(&operation) == Some(Access::WorkspaceRead) {
            return Err(error(
                "E0407",
                span,
                format!(
                    "agent tool `{operation}` requires a path; declare a named tool with {{ path: \"relative/path\" }} and select it at agent.run"
                ),
            ));
        }
        Ok(ToolChoice { operation, path })
    }

    fn tool_operation(&self, operation: &OperationRef<'_>) -> Result<String> {
        let (package, name, version) = self.operation_ref(operation)?;
        let id = format!("{package}.{name}@{version}");
        if operation_access(&id).is_none() {
            return Err(error(
                "tools.contract_mismatch",
                operation.path.span,
                format!(
                    "unsupported locked agent tool `{id}`; use an exact built-in operation version"
                ),
            ));
        }
        Ok(id)
    }

    pub(crate) fn tool_ceiling(
        &self,
        expr: Option<&Expression<'_>>,
        span: Span,
    ) -> Result<Vec<String>> {
        let mut ids = Vec::new();
        for entry in list(expr, span, "E0407")? {
            let ExpressionKind::Operation(operation) = &entry.kind else {
                return Err(error(
                    "E0407",
                    entry.span,
                    "accepts requires exact alias.operation@version references",
                ));
            };
            unique(&mut ids, self.tool_operation(operation)?, entry.span)?;
        }
        Ok(ids)
    }

    pub(crate) fn declare_tool(
        &mut self,
        prefix: &str,
        tool: &'s ToolDeclaration<'s>,
    ) -> Result<()> {
        let span = match tool {
            ToolDeclaration::Binding { name, .. } | ToolDeclaration::List { name, .. } => name.span,
        };
        if !self.tools_selected {
            return Err(contract_required(span));
        }
        let (name, value) = match tool {
            ToolDeclaration::Binding {
                name,
                operation,
                properties,
            } => {
                let operation = self.tool_operation(&operation.kind)?;
                let fields = crate::compiler::properties(properties)?;
                let path = if fields.is_empty() {
                    None
                } else {
                    if operation_access(&operation) != Some(Access::WorkspaceRead) {
                        return Err(error(
                            "E0407",
                            name.span,
                            "binding restrictions are supported only for workspace list_files, read_file, and search",
                        ));
                    }
                    let path = fields.get("path").filter(|_| fields.len() == 1)
                        .and_then(|expr| string(expr))
                        .filter(|path| restricted_path(path))
                        .ok_or_else(|| error("E0407", name.span, "expected a single path field with a canonical, non-root workspace-relative string literal"))?;
                    Some(path)
                };
                (
                    name,
                    ToolName::Binding(self.bind_tool(operation, path, name.span)?),
                )
            }
            ToolDeclaration::List { name, entries } => {
                (name, ToolName::List(self.tool_entries(prefix, entries)?))
            }
        };
        match self
            .tool_names
            .entry(prefix.to_owned())
            .or_default()
            .entry(name.kind)
        {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(value);
            }
            std::collections::btree_map::Entry::Occupied(_) => {
                return Err(error(
                    "E0407",
                    name.span,
                    "duplicate tool binding or list name",
                ));
            }
        }
        Ok(())
    }

    fn tool_name(&self, mut prefix: &str, name: &Name<'_>) -> Result<&ToolName> {
        loop {
            if let Some(tool) = self
                .tool_names
                .get(prefix)
                .and_then(|names| names.get(name.kind))
            {
                return Ok(tool);
            }
            if prefix.is_empty() {
                return Err(error("E0407", name.span, "unknown tool binding or list"));
            }
            prefix = prefix.rsplit_once('/').map_or("", |(parent, _)| parent);
        }
    }

    fn tool_entries(&self, prefix: &str, entries: &[Expression<'_>]) -> Result<Vec<ToolChoice>> {
        let mut choices: Vec<ToolChoice> = Vec::new();
        for entry in entries {
            let choice = match &entry.kind {
                ExpressionKind::Operation(operation) => {
                    self.bind_tool(self.tool_operation(operation)?, None, entry.span)?
                }
                ExpressionKind::Name(name) => match self.tool_name(prefix, name)? {
                    ToolName::Binding(id) => id.clone(),
                    ToolName::List(_) => {
                        return Err(error(
                            "E0407",
                            entry.span,
                            "tool lists cannot nest; use tools: list_name to select one list",
                        ));
                    }
                },
                _ => {
                    return Err(error(
                        "E0407",
                        entry.span,
                        "tools requires a binding name or exact alias.operation@version",
                    ));
                }
            };
            if choices
                .iter()
                .any(|item| item.operation == choice.operation)
            {
                return Err(duplicate(&choice.operation, entry.span));
            }
            choices.push(choice);
        }
        Ok(choices)
    }

    pub(crate) fn tool_choices(
        &self,
        path: &str,
        choice: Option<&Expression<'_>>,
    ) -> Result<Vec<ToolChoice>> {
        let Some(choice) = choice else {
            return Ok(Vec::new());
        };
        if matches!(&choice.kind, ExpressionKind::List(items) if items.is_empty()) {
            return Ok(Vec::new());
        }
        if !self.tools_selected {
            return Err(contract_required(choice.span));
        }
        let prefix = path.rsplit_once('/').map_or("", |(prefix, _)| prefix);
        if let ExpressionKind::Name(name) = &choice.kind {
            return match self.tool_name(prefix, name)? {
                ToolName::List(ids) => Ok(ids.clone()),
                ToolName::Binding(_) => Err(error(
                    "E0407",
                    name.span,
                    "use tools: [binding_name] to select an individual binding",
                )),
            };
        }
        self.tool_entries(prefix, list(Some(choice), choice.span, "E0407")?)
    }
}

pub(crate) type ToolNames<'s> = BTreeMap<String, BTreeMap<&'s str, ToolName>>;

fn unique(ids: &mut Vec<String>, id: String, span: Span) -> Result<()> {
    if ids.contains(&id) {
        return Err(duplicate(&id, span));
    }
    ids.push(id);
    Ok(())
}

fn duplicate(id: &str, span: Span) -> crate::Error {
    error("E0407", span, format!("duplicate agent tool `{id}`"))
}
