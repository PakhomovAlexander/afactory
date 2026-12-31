use std::collections::{BTreeMap, BTreeSet};

use afl_lang::{Span, ast::*};
use serde_json::Value as Json;

use crate::{Result, authority::list, compiler::Compiler, error};

pub(crate) const CONTRACT: &str = "afl.tools/1";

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

fn operation_access(id: &str) -> Option<Access> {
    match id {
        "@af/workspace@1.list_files@1"
        | "@af/workspace@1.read_file@1"
        | "@af/workspace@1.search@1" => Some(Access::WorkspaceRead),
        "@af/git@1.apply_patch@1" | "@std/exec@1.run@1" | "@af/media@1.generate_art@1" => {
            Some(Access::Write)
        }
        "@af/podcast@1.script_outline@1" => Some(Access::Pure),
        _ => None,
    }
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

pub(crate) fn validate_ir_call(value: &Json, contract: Option<&str>) -> bool {
    let ids = |key| {
        let entries = value.get(key)?.as_array()?;
        let mut ids = BTreeSet::new();
        for entry in entries {
            let id = entry.as_str()?;
            if operation_access(id).is_none() || !ids.insert(id) {
                return None;
            }
        }
        Some(ids)
    };
    let (Some(accepts), Some(tools), Some(read_only)) =
        (ids("accepts"), ids("tools"), value["read_only"].as_bool())
    else {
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

pub(crate) enum ToolName {
    Binding(String),
    List(Vec<String>),
}

impl<'s> Compiler<'s> {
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
                if !properties.is_empty() {
                    return Err(error(
                        "E0407",
                        name.span,
                        "this tool contract slice only supports built-in binding defaults; use an empty binding record",
                    ));
                }
                (
                    name,
                    ToolName::Binding(self.tool_operation(&operation.kind)?),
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

    fn tool_entries(&self, prefix: &str, entries: &[Expression<'_>]) -> Result<Vec<String>> {
        let mut ids = Vec::new();
        for entry in entries {
            let id = match &entry.kind {
                ExpressionKind::Operation(operation) => self.tool_operation(operation)?,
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
            unique(&mut ids, id, entry.span)?;
        }
        Ok(ids)
    }

    pub(crate) fn tool_choices(
        &self,
        path: &str,
        choice: Option<&Expression<'_>>,
    ) -> Result<Vec<String>> {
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
        return Err(error("E0407", span, format!("duplicate agent tool `{id}`")));
    }
    ids.push(id);
    Ok(())
}
